// Runs the layr v2 CLI. The app has no other way into a store: every view reads `layr ... --json`, and every action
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

    /// The default Layr v2 home directory (`~/.layr`).
    static var defaultHome: String { "\(home)/.layr" }

    /// Extra LAYR_HOME configured in Settings, if any.
    static var configuredHome: String? {
        let set = (UserDefaults.standard.string(forKey: Prefs.layrRoot) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        return set.isEmpty ? nil : (set as NSString).expandingTildeInPath
    }

    /// Discovers all Layr v2 home directories on this Mac:
    /// 1) Extra home from Settings, 2) LaunchAgents (`LAYR_HOME` env var or `--home` arg), 3) `~/.layr`.
    static func discoverHomes() -> [(path: String, sources: [String])] {
        var order: [String] = []
        var sourcesByPath: [String: [String]] = [:]
        let fm = FileManager.default

        func add(_ raw: String, source: String) {
            let expanded = ((raw as NSString).expandingTildeInPath as NSString).standardizingPath
            guard !expanded.isEmpty else { return }
            if sourcesByPath[expanded] == nil {
                order.append(expanded)
                sourcesByPath[expanded] = [source]
            } else if !(sourcesByPath[expanded]!.contains(source)) {
                sourcesByPath[expanded]!.append(source)
            }
        }

        if let extra = configuredHome {
            add(extra, source: "Settings")
        }

        // Inspect Layr LaunchAgents for LAYR_HOME or `--home <path>`.
        let agentsDir = "\(home)/Library/LaunchAgents"
        if let files = try? fm.contentsOfDirectory(atPath: agentsDir) {
            for file in files.sorted() where file.hasSuffix(".plist") {
                let path = "\(agentsDir)/\(file)"
                guard let data = fm.contents(atPath: path),
                      let plist = try? PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any],
                      let label = plist["Label"] as? String, Jobs.isLayr(label) else { continue }
                if let env = plist["EnvironmentVariables"] as? [String: String],
                   let layrHome = env["LAYR_HOME"], !layrHome.isEmpty {
                    add(layrHome, source: label)
                }
                if let args = plist["ProgramArguments"] as? [String] {
                    for i in args.indices {
                        if args[i] == "--home", i + 1 < args.count {
                            add(args[i + 1], source: label)
                        } else if args[i].hasPrefix("--home=") {
                            add(String(args[i].dropFirst("--home=".count)), source: label)
                        }
                    }
                }
            }
        }

        // Default ~/.layr if present or if no other home was found.
        if fm.fileExists(atPath: defaultHome) || order.isEmpty {
            add(defaultHome, source: "default")
        }

        // Keep only directories that look like a Layr v2 home (or were explicitly added in Settings / fallback).
        let valid = order.filter { p in
            let isExplicit = sourcesByPath[p]?.contains("Settings") == true
            return isExplicit
                || fm.fileExists(atPath: "\(p)/projects")
                || fm.fileExists(atPath: "\(p)/objects")
                || fm.fileExists(atPath: "\(p)/identity.json")
        }
        let finalOrder = valid.isEmpty ? order : valid
        return finalOrder.map { ($0, sourcesByPath[$0] ?? []) }
    }

    static func environment(layrHome: String? = nil) -> [String: String] {
        var env = ProcessInfo.processInfo.environment
        // An app started from Finder has a short PATH; layr runs git and other tools.
        let extra = ["\(home)/.local/bin", "/usr/local/bin", "/opt/homebrew/bin"]
        env["PATH"] = (extra + [env["PATH"] ?? "/usr/bin:/bin:/usr/sbin:/sbin"]).joined(separator: ":")
        env["NO_COLOR"] = "1"
        if let layrHome {
            env["LAYR_HOME"] = layrHome
        }
        if let token = UserDefaults.standard.string(forKey: Prefs.tokenFile), !token.isEmpty {
            env["LAYR_GATEWAY_TOKEN_FILE"] = (token as NSString).expandingTildeInPath
        }
        return env
    }

    /// Runs `layr` against `layrHome` and optional `project` / `line`.
    static func run(_ args: [String], home layrHome: String? = nil, project: String? = nil, line: String? = nil,
                    cwd: String? = nil, timeout: TimeInterval = 300) async -> CommandResult {
        var prefix: [String] = []
        if let layrHome { prefix += ["--home", layrHome] }
        if let project { prefix += ["-p", project] }
        if let line { prefix += ["-l", line] }
        return await Shell.run(binary, prefix + args, cwd: cwd, env: environment(layrHome: layrHome), timeout: timeout)
    }

    static func run(_ args: [String], in project: ProjectRef, line: String? = nil, cwd: String? = nil,
                    timeout: TimeInterval = 300) async -> CommandResult {
        await run(args, home: project.home, project: project.name, line: line, cwd: cwd, timeout: timeout)
    }

    /// Runs a command that prints JSON and decodes it.
    static func json<T: Decodable>(_ type: T.Type, _ args: [String], home layrHome: String? = nil,
                                   project: String? = nil, line: String? = nil, cwd: String? = nil,
                                   timeout: TimeInterval = 300) async throws -> T {
        let result = await run(args, home: layrHome, project: project, line: line, cwd: cwd, timeout: timeout)
        guard result.ok else {
            throw CommandError(command: display(args, home: layrHome, project: project, line: line), result: result)
        }
        return try JSONDecoder().decode(T.self, from: result.stdout)
    }

    static func json<T: Decodable>(_ type: T.Type, _ args: [String], in project: ProjectRef, line: String? = nil,
                                   timeout: TimeInterval = 300) async throws -> T {
        try await json(type, args, home: project.home, project: project.name, line: line, timeout: timeout)
    }

    /// Reads the CLI binary version from `layr --version` (e.g. `"2.5.1"`).
    static func binaryVersion() async -> String? {
        let r = await Shell.run(binary, ["--version"], env: environment(), timeout: 15)
        guard r.ok else { return nil }
        let parts = r.text.trimmingCharacters(in: .whitespacesAndNewlines).split(whereSeparator: \.isWhitespace)
        guard parts.count >= 2 else { return nil }
        return String(parts[1])
    }

    /// The command as a person types it.
    static func display(_ args: [String], home layrHome: String? = nil, project: String? = nil, line: String? = nil) -> String {
        var full = ["layr"]
        if let layrHome, layrHome != defaultHome { full += ["--home", layrHome] }
        if let project { full += ["-p", project] }
        if let line { full += ["-l", line] }
        return (full + args).map(quote).joined(separator: " ")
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
    /// Short 10-character hex OID prefix.
    var short: String {
        let trimmed = trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.count > 10 ? String(trimmed.prefix(10)) : trimmed
    }
}
