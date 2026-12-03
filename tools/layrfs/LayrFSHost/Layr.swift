// Runs the layr CLI. The app has no other way into a store: every view reads `layr ... --json`, and every action
// is a layr (or launchctl) command, so the app shows what the CLI shows and does what a person could type.

import Foundation

struct CommandResult: Sendable {
    let status: Int32
    let stdout: Data
    let stderr: String

    var ok: Bool { status == 0 }
    var text: String { String(decoding: stdout, as: UTF8.self) }
    /// The output a person reads: stdout, then stderr.
    var combined: String {
        let out = text.trimmingCharacters(in: .newlines)
        let err = stderr.trimmingCharacters(in: .newlines)
        if out.isEmpty { return err }
        if err.isEmpty { return out }
        return out + "\n" + err
    }
    /// The last line of stderr, for an error message in a list.
    var error: String {
        let lines = stderr.split(separator: "\n").map(String.init).filter { !$0.isEmpty }
        return lines.last ?? (ok ? "" : "exit \(status)")
    }
}

struct CommandError: LocalizedError {
    let command: String
    let result: CommandResult
    var errorDescription: String? { "\(command): \(result.error)" }
}

/// The output of one pipe, written by its reader thread and read after the group ends.
final class Buffer: @unchecked Sendable {
    private let lock = NSLock()
    private var data = Data()
    func set(_ d: Data) { lock.lock(); data = d; lock.unlock() }
    func get() -> Data { lock.lock(); defer { lock.unlock() }; return data }
}

enum Shell {
    /// Runs a program and collects its output. The pipes are read while it runs, so a large output never blocks it.
    static func run(_ program: String, _ args: [String], cwd: String? = nil, env: [String: String]? = nil,
                    timeout: TimeInterval = 300) async -> CommandResult {
        await withCheckedContinuation { (cont: CheckedContinuation<CommandResult, Never>) in
            let p = Process()
            p.executableURL = URL(fileURLWithPath: program)
            p.arguments = args
            if let cwd { p.currentDirectoryURL = URL(fileURLWithPath: cwd) }
            p.environment = env ?? Layr.environment()
            let out = Pipe(), err = Pipe()
            p.standardOutput = out
            p.standardError = err
            p.standardInput = FileHandle.nullDevice
            let group = DispatchGroup()
            let outData = Buffer(), errData = Buffer()
            group.enter()
            DispatchQueue.global().async {
                outData.set(out.fileHandleForReading.readDataToEndOfFile())
                group.leave()
            }
            group.enter()
            DispatchQueue.global().async {
                errData.set(err.fileHandleForReading.readDataToEndOfFile())
                group.leave()
            }
            p.terminationHandler = { proc in
                let status = proc.terminationStatus
                group.notify(queue: .global()) {
                    cont.resume(returning: CommandResult(status: status, stdout: outData.get(),
                                                         stderr: String(decoding: errData.get(), as: UTF8.self)))
                }
            }
            do {
                try p.run()
            } catch {
                try? out.fileHandleForWriting.close()
                try? err.fileHandleForWriting.close()
                cont.resume(returning: CommandResult(status: 127, stdout: Data(), stderr: "\(program): \(error.localizedDescription)"))
                return
            }
            DispatchQueue.global().asyncAfter(deadline: .now() + timeout) {
                if p.isRunning { p.terminate() }
            }
        }
    }
}

enum Layr {
    static let home = FileManager.default.homeDirectoryForCurrentUser.path

    /// The layr binary: the one set in Settings, else the first of the usual places.
    static var binary: String {
        let set = UserDefaults.standard.string(forKey: Prefs.layrPath) ?? ""
        if !set.isEmpty { return (set as NSString).expandingTildeInPath }
        for path in ["\(home)/.local/bin/layr", "/usr/local/bin/layr", "/opt/homebrew/bin/layr"]
        where FileManager.default.isExecutableFile(atPath: path) {
            return path
        }
        return "/usr/local/bin/layr"
    }

    static var installed: Bool { FileManager.default.isExecutableFile(atPath: binary) }

    /// The store of the commands of no project (`store list`, `store-version`): LAYR_ROOT from Settings, else the
    /// daemon's, else layr's own default. An app opened from Finder has no LAYR_ROOT of the shell; without the daemon's
    /// it showed an empty store and "project 'layr' not found". The views show the projects of all stores.
    static var root: String? {
        let set = UserDefaults.standard.string(forKey: Prefs.layrRoot) ?? ""
        if !set.isEmpty { return (set as NSString).expandingTildeInPath }
        return daemonRoot
    }

    /// LAYR_ROOT in the environment of the daemon job (~/Library/LaunchAgents/ws.layr.daemon.plist).
    static var daemonRoot: String? {
        guard let data = FileManager.default.contents(atPath: "\(home)/Library/LaunchAgents/ws.layr.daemon.plist"),
              let plist = try? PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any],
              let env = plist["EnvironmentVariables"] as? [String: String],
              let root = env["LAYR_ROOT"], !root.isEmpty else { return nil }
        return (root as NSString).expandingTildeInPath
    }

    /// The default store of layr: the store without LAYR_ROOT.
    static var builtinRoot: String { "\(home)/Library/Application Support/layr" }

    static func environment(root: String? = Layr.root) -> [String: String] {
        var env = ProcessInfo.processInfo.environment
        // An app started from Finder has a short PATH; layr runs git and other tools.
        let extra = ["\(home)/.local/bin", "/usr/local/bin", "/opt/homebrew/bin"]
        env["PATH"] = (extra + [env["PATH"] ?? "/usr/bin:/bin:/usr/sbin:/sbin"]).joined(separator: ":")
        env["NO_COLOR"] = "1"
        if let root { env["LAYR_ROOT"] = root }
        if let token = UserDefaults.standard.string(forKey: Prefs.tokenFile), !token.isEmpty {
            env["LAYR_GATEWAY_TOKEN_FILE"] = (token as NSString).expandingTildeInPath
        }
        return env
    }

    /// Runs layr in the store `root` (nil: `Layr.root`), for `project` when one is given.
    static func run(_ args: [String], root: String? = nil, project: String? = nil, cwd: String? = nil,
                    timeout: TimeInterval = 300) async -> CommandResult {
        var full = args
        if let project { full = ["--project", project] + args }
        return await Shell.run(binary, full, cwd: cwd, env: environment(root: root ?? Layr.root), timeout: timeout)
    }

    static func run(_ args: [String], in project: ProjectRef, cwd: String? = nil, timeout: TimeInterval = 300) async -> CommandResult {
        await run(args, root: project.store, project: project.name, cwd: cwd, timeout: timeout)
    }

    /// Runs a command that prints JSON and decodes it.
    static func json<T: Decodable>(_ type: T.Type, _ args: [String], root: String? = nil, project: String? = nil,
                                   cwd: String? = nil, timeout: TimeInterval = 300) async throws -> T {
        let result = await run(args, root: root, project: project, cwd: cwd, timeout: timeout)
        guard result.ok else {
            throw CommandError(command: display(args, root: root, project: project), result: result)
        }
        return try JSONDecoder().decode(T.self, from: result.stdout)
    }

    static func json<T: Decodable>(_ type: T.Type, _ args: [String], in project: ProjectRef, timeout: TimeInterval = 300)
        async throws -> T {
        try await json(type, args, root: project.store, project: project.name, timeout: timeout)
    }

    /// The command as a person types it; a store other than `Layr.root` comes as LAYR_ROOT=.
    static func display(_ args: [String], root: String? = nil, project: String? = nil) -> String {
        var full = ["layr"]
        if let project { full += ["--project", project] }
        let env = root.flatMap { $0 == Layr.root ? nil : "LAYR_ROOT=\(quote($0)) " } ?? ""
        return env + (full + args).map(quote).joined(separator: " ")
    }

    private static func quote(_ s: String) -> String { s.contains(" ") ? "'\(s)'" : s }
}

enum Launchd {
    static var domain: String { "gui/\(getuid())" }

    static func run(_ args: [String]) async -> CommandResult {
        await Shell.run("/bin/launchctl", args)
    }
}

enum Prefs {
    static let layrPath = "layrPath"
    static let layrRoot = "layrRoot"
    static let tokenFile = "tokenFile"
    static let remote = "remote"
    static let interval = "refreshSeconds"
    static let notify = "notifications"
}

extension String {
    /// The first 8 characters of a layr id, as layr prints it.
    var short: String {
        let hex = replacingOccurrences(of: "-", with: "")
        // `layr log --oneline` names a state by the first 7 characters of the last group of its id.
        return hex.count == 32 ? String(hex.suffix(12).prefix(7)) : String(prefix(8))
    }
}
