// The launchd jobs of layr on this Mac (~/Library/LaunchAgents/ws.layr.* and dev.layr.*): the daemon, follow,
// approve, checks, release. A plist renamed to `.moved-to-<host>` is a job that runs on another machine now.

import Foundation

struct Job: Identifiable, Hashable {
    let label: String
    let plist: String
    let program: String
    let logs: [String]
    /// The machine the job moved to, for a `.moved-to-<host>` plist.
    let movedTo: String?
    var loaded = false
    var pid: Int?
    var lastExit: Int?
    var id: String { label + (movedTo ?? "") }

    var running: Bool { pid != nil }
    var failing: Bool { movedTo == nil && loaded && pid == nil && (lastExit ?? 0) != 0 }
    var stateText: String {
        if let movedTo { return "moved to \(movedTo)" }
        if !loaded { return "not loaded" }
        if let pid { return "running (pid \(pid))" }
        if let lastExit, lastExit != 0 { return "last exit \(lastExit)" }
        return "idle"
    }
}

enum Jobs {
    static var agents: String { "\(Layr.home)/Library/LaunchAgents" }

    static func isLayr(_ label: String) -> Bool {
        label.hasPrefix("ws.layr.") || label.hasPrefix("dev.layr.") || label.hasPrefix("com.attar.layr")
    }

    static func load() async -> [Job] {
        let files = (try? FileManager.default.contentsOfDirectory(atPath: agents)) ?? []
        var jobs: [Job] = []
        for file in files.sorted() {
            let moved = file.range(of: ".plist.moved-to-").map { String(file[$0.upperBound...]) }
            guard file.hasSuffix(".plist") || moved != nil else { continue }
            let path = "\(agents)/\(file)"
            guard let data = FileManager.default.contents(atPath: path),
                  let plist = try? PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any],
                  let label = plist["Label"] as? String, isLayr(label) else { continue }
            let args = (plist["ProgramArguments"] as? [String]) ?? [plist["Program"] as? String].compactMap { $0 }
            jobs.append(Job(label: label, plist: path, program: args.joined(separator: " "),
                            logs: logPaths(plist, args), movedTo: moved))
        }
        // `launchctl list` prints `<pid or -> <last exit> <label>` for each loaded job.
        let list = await Launchd.run(["list"])
        var state: [String: (Int?, Int?)] = [:]
        for row in list.text.split(separator: "\n").dropFirst() {
            let cols = row.split(separator: "\t").map(String.init)
            if cols.count == 3 { state[cols[2]] = (Int(cols[0]), Int(cols[1])) }
        }
        for i in jobs.indices where jobs[i].movedTo == nil {
            if let (pid, exit) = state[jobs[i].label] {
                jobs[i].loaded = true
                jobs[i].pid = pid
                jobs[i].lastExit = exit
            }
        }
        return jobs
    }

    /// The log files of a job: its StandardOutPath and StandardErrorPath, and the `>>file` of a `sh -c` command.
    static func logPaths(_ plist: [String: Any], _ args: [String]) -> [String] {
        var paths: [String] = []
        for key in ["StandardOutPath", "StandardErrorPath"] {
            if let p = plist[key] as? String { paths.append(p) }
        }
        let text = args.joined(separator: " ")
        if let regex = try? NSRegularExpression(pattern: #">>?\s*"?([^"\s]+)"#) {
            for m in regex.matches(in: text, range: NSRange(text.startIndex..., in: text)) {
                if let r = Range(m.range(at: 1), in: text) {
                    let p = String(text[r]).replacingOccurrences(of: "$HOME", with: Layr.home)
                    if p.hasPrefix("/") && !p.hasPrefix("/dev/") { paths.append(p) }
                }
            }
        }
        // A job script may log in ~/Library/Logs/layr-checks/<name>.log.
        let name = plist["Label"].flatMap { $0 as? String }?.replacingOccurrences(of: "ws.layr.", with: "") ?? ""
        let guess = "\(Layr.home)/Library/Logs/layr-checks/\(name).log"
        if FileManager.default.fileExists(atPath: guess) { paths.append(guess) }
        var seen = Set<String>()
        return paths.filter { seen.insert($0).inserted }
    }

    /// The last lines of a log file, read from its end.
    static func tail(_ path: String, lines: Int = 200) -> String {
        guard let handle = FileHandle(forReadingAtPath: path) else { return "(no file \(path))" }
        defer { try? handle.close() }
        let size = (try? handle.seekToEnd()) ?? 0
        let start = size > 256_000 ? size - 256_000 : 0
        try? handle.seek(toOffset: start)
        let text = String(decoding: handle.readDataToEndOfFile(), as: UTF8.self)
        return text.split(separator: "\n", omittingEmptySubsequences: false).suffix(lines).joined(separator: "\n")
    }

    static func restart(_ job: Job) async -> CommandResult {
        await Launchd.run(["kickstart", "-k", "\(Launchd.domain)/\(job.label)"])
    }

    static func stop(_ job: Job) async -> CommandResult {
        await Launchd.run(["bootout", "\(Launchd.domain)/\(job.label)"])
    }

    static func start(_ job: Job) async -> CommandResult {
        await Launchd.run(["bootstrap", Launchd.domain, job.plist])
    }
}
