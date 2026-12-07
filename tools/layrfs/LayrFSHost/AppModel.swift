// Application state for Layr.app (v2.5), refreshed from the layr CLI on a timer across every discovered LAYR_HOME.

import AppKit
import FSKit
import Observation
import ServiceManagement
import UserNotifications

let moduleID = "dev.layr.fshost.fs"

enum ModuleState: String {
    case enabled, disabled, missing
}

func moduleState() async throws -> ModuleState {
    let mine = try await FSClient.shared.installedExtensions.filter { $0.bundleIdentifier == moduleID }
    if mine.isEmpty { return .missing }
    return mine.contains { $0.isEnabled } ? .enabled : .disabled
}

/// One thing that needs a person's attention, for the overview and the menu bar.
struct Issue: Identifiable, Hashable {
    enum Level: Int { case info, warning, error }
    let level: Level
    let text: String
    let section: Pane
    var id: String { text }
}

enum Pane: String, CaseIterable, Identifiable {
    case overview = "Overview", lines = "Workspaces", caches = "Caches & Layers", queue = "Queue & Reviews",
         machines = "Peers & Remotes", jobs = "Jobs", troubleshoot = "Troubleshoot"
    var id: String { rawValue }
    var icon: String {
        switch self {
        case .overview: "gauge.with.dots.needle.33percent"
        case .lines: "point.3.connected.trianglepath.dotted"
        case .caches: "internaldrive"
        case .queue: "tray.full"
        case .machines: "network"
        case .jobs: "clock.arrow.2.circlepath"
        case .troubleshoot: "stethoscope"
        }
    }
}

/// A command the app runs for a person; the console sheet shows its output.
struct ConsoleRun: Identifiable {
    let id = UUID()
    let title: String
    let command: String
    var output = ""
    var running = true
    var status: Int32?
}

/// Where a command of an action runs: a project in a home, or a home alone.
struct Target: Hashable {
    let home: String?
    let project: String?
    let line: String?
    init(home: String? = nil, project: String? = nil, line: String? = nil) {
        self.home = home
        self.project = project
        self.line = line
    }
    init(_ p: ProjectRef, line: String? = nil) { self.init(home: p.home, project: p.name, line: line) }
}

@MainActor
@Observable
final class AppModel {
    /// The pane the window shows; it opens on the last one.
    var section: Pane = Pane(rawValue: UserDefaults.standard.string(forKey: "pane") ?? "") ?? .overview {
        didSet {
            UserDefaults.standard.set(section.rawValue, forKey: "pane")
            if section == .machines { Task { await refreshNetwork() } }
        }
    }

    var binaryVersion: String?
    var homes: [FoundHome] = []
    var projects: [ProjectRef] = []
    var doctors: [String: DoctorReport] = [:]
    var homeErrors: [String: String] = [:]
    var daemonStatuses: [String: DaemonStatus] = [:]
    var sysStats: [String: SysStats] = [:]

    var fsState: ModuleState?
    var jobs: [Job] = []

    var lines: [Scoped<WorkspaceLine>] = []
    var linesErrors: [String] = []
    var layers: [Scoped<LayerInfo>] = []
    var layersErrors: [String] = []
    var changes: [Scoped<ChangeRecord>] = []
    var changesErrors: [String] = []

    var peerIdentities: [String: PeerIdentity] = [:]
    var pairedPeers: [String: [PairedPeer]] = [:]
    var remotes: [String: [NamedRemote]] = [:]
    var networkErrors: [String] = []

    var release: Release?
    var releaseError: String?
    var freeSpace: [String: Int64] = [:]
    var lastRefresh: Date?
    var refreshing = false
    var console: ConsoleRun?

    private var started = false
    private var promptedFS = false
    private var seenChanges: [String: String]?
    private var lastRelease: String?

    var interval: TimeInterval {
        let v = UserDefaults.standard.double(forKey: Prefs.interval)
        return v >= 10 ? v : 30
    }

    /// Primary Layr daemon LaunchAgent, if configured.
    var daemonJob: Job? {
        let active = jobs.filter { $0.movedTo == nil }
        return active.first { $0.program.contains("daemon start") && $0.running }
            ?? active.first { $0.label == "ws.layr.daemon" || $0.label.contains("layr-v2-host") || $0.program.contains("daemon start") }
    }

    /// Any running local daemon reported by `layr daemon status --json`.
    var activeDaemon: (home: String, status: DaemonStatus)? {
        for h in homes {
            if let st = daemonStatuses[h.path], st.running { return (h.path, st) }
        }
        return nil
    }

    var updateAvailable: Bool {
        guard let release, let have = binaryVersion else { return false }
        return Updates.newer(release.version, than: have)
    }

    var queuedChanges: [Scoped<ChangeRecord>] { changes.filter { $0.item.status == "queued" } }
    var openChanges: [Scoped<ChangeRecord>] { changes.filter { $0.item.status == "open" } }
    var mergedChanges: [Scoped<ChangeRecord>] { changes.filter { $0.item.status == "merged" } }

    /// The name of a project, with its home when projects from more than one home are shown.
    func label(_ p: ProjectRef) -> String {
        Set(projects.map(\.home)).count > 1 ? "\(p.name) (\(p.homeName))" : p.name
    }

    func homeLabel(_ path: String) -> String {
        homes.first { $0.path == path }?.displayName ?? (path as NSString).lastPathComponent
    }

    /// The project that most actions default to.
    var mainProject: ProjectRef? { projects.first }

    /// Aggregate `layr-cc` & `layr-rustc` action cache counters across all homes.
    var totalCcHits: Int64 { sysStats.values.reduce(0) { $0 + ($1.action_cache?.totalHits ?? 0) } }
    var totalCcLookups: Int64 { sysStats.values.reduce(0) { $0 + ($1.action_cache?.totalLookups ?? 0) } }
    var totalRustcHits: Int64 { sysStats.values.reduce(0) { $0 + ($1.rustc_cache?.totalHits ?? 0) } }
    var totalRustcLookups: Int64 { sysStats.values.reduce(0) { $0 + ($1.rustc_cache?.totalLookups ?? 0) } }
    var totalObjectBytes: Int64 { doctors.values.reduce(0) { $0 + ($1.objects_bytes ?? 0) } }
    var totalCacheBytes: Int64 { sysStats.values.reduce(0) { $0 + ($1.caches?.total_bytes ?? 0) } }

    var issues: [Issue] {
        var out: [Issue] = []
        if !Layr.installed {
            out.append(Issue(level: .error, text: "layr is not installed at \(Layr.binary)", section: .overview))
        }
        for home in homes {
            if let e = homeErrors[home.path] {
                out.append(Issue(level: .error, text: "Home \(home.displayName): \(e)", section: .troubleshoot))
            }
        }
        if !homes.isEmpty && projects.isEmpty && homeErrors.isEmpty {
            out.append(Issue(level: .warning, text: "No Layr projects found in \(homes.count) home(s)", section: .overview))
        }
        if let d = daemonJob, !d.running, activeDaemon == nil {
            out.append(Issue(level: .warning, text: "Daemon job \(d.label) is not running (\(d.stateText))", section: .jobs))
        }
        switch fsState {
        case .disabled: out.append(Issue(level: .warning, text: "LayrFS is off: turn it on in File System Extensions", section: .overview))
        case .missing: out.append(Issue(level: .warning, text: "LayrFS extension is not registered", section: .overview))
        default: break
        }
        for job in jobs where job.failing {
            out.append(Issue(level: .warning, text: "Job \(job.label): \(job.stateText)", section: .jobs))
        }
        for (path, free) in freeSpace.sorted(by: { $0.key < $1.key }) where free < 20_000_000_000 {
            out.append(Issue(level: .warning, text: "Only \(free.bytes) free on \(homeLabel(path))", section: .caches))
        }
        if updateAvailable, let release {
            out.append(Issue(level: .info, text: "layr \(release.version) is available", section: .overview))
        }
        return out
    }

    var health: Issue.Level? { issues.map(\.level).max { $0.rawValue < $1.rawValue } }

    // MARK: refresh

    func start() {
        guard !started else { return }
        started = true
        Task {
            if UserDefaults.standard.object(forKey: Prefs.notify) as? Bool ?? true { _ = await Self.enableNotifications() }
        }
        Task {
            await refresh()
            await checkUpdates()
        }
        Task {
            while true {
                try? await Task.sleep(for: .seconds(interval))
                await refresh()
            }
        }
        Task {
            while true {
                try? await Task.sleep(for: .seconds(6 * 3600))
                await checkUpdates()
            }
        }
    }

    func refresh() async {
        guard !refreshing else { return }
        refreshing = true
        defer { refreshing = false; lastRefresh = Date() }
        async let ver = Layr.binaryVersion()
        async let fs: Void = refreshFS()
        async let jobsDone: Void = refreshJobs()
        await refreshHomes()
        binaryVersion = await ver
        _ = await (fs, jobsDone)
        await refreshLists()
        if section == .machines { await refreshNetwork() }
    }

    /// Discovers all Layr v2 homes and probes `sys doctor`, `daemon status`, and `sys stats` for each.
    func refreshHomes() async {
        let found = Layr.discoverHomes().map { FoundHome(path: $0.path, sources: $0.sources) }
        let results = await Self.each(found) { home in
            async let doctor = Self.load(DoctorReport.self, ["sys", "doctor", "--json"], home: home.path, timeout: 30)
            async let daemonRaw = Layr.run(["daemon", "status", "--json"], home: home.path, timeout: 15)
            async let stats = Self.load(SysStats.self, ["sys", "stats", "--json"], home: home.path, timeout: 30)
            return await (doctor, daemonRaw, stats)
        }

        var nextDoctors: [String: DoctorReport] = [:]
        var nextErrors: [String: String] = [:]
        var nextDaemons: [String: DaemonStatus] = [:]
        var nextStats: [String: SysStats] = [:]
        var nextProjects: [ProjectRef] = []

        for (home, (doctor, daemonRaw, stats)) in results {
            switch doctor {
            case .success(let report):
                nextDoctors[home.path] = report
                for proj in report.projects.sorted() {
                    nextProjects.append(ProjectRef(home: home.path, name: proj))
                }
            case .failure(let err):
                nextErrors[home.path] = err.localizedDescription
            }
            if daemonRaw.ok, let decoded = try? JSONDecoder().decode(DaemonStatus.self, from: daemonRaw.stdout) {
                nextDaemons[home.path] = decoded
            }
            if case .success(let s) = stats {
                nextStats[home.path] = s
            }
        }

        var free: [String: Int64] = [:]
        for home in found {
            let values = try? URL(fileURLWithPath: home.path).resourceValues(forKeys: [.volumeAvailableCapacityForImportantUsageKey])
            if let v = values?.volumeAvailableCapacityForImportantUsage { free[home.path] = v }
        }

        homes = found
        doctors = nextDoctors
        homeErrors = nextErrors
        daemonStatuses = nextDaemons
        sysStats = nextStats
        projects = nextProjects
        freeSpace = free
    }

    func refreshFS() async {
        fsState = try? await moduleState()
        if fsState == .disabled && !promptedFS {
            promptedFS = true
            _ = FSClient.shared.openFileSystemExtensionsSettings()
        }
    }

    func refreshJobs() async {
        jobs = await Jobs.load()
    }

    /// Loads workspaces (`fork --list`), stacked layers (`layer list`), and reviews/queue (`review ls`) for all projects.
    func refreshLists() async {
        let results = await Self.each(projects) { p in
            async let l = Self.load([WorkspaceLine].self, ["fork", "--list", "--json"], in: p, timeout: 60)
            async let ly = Self.load([LayerInfo].self, ["layer", "list", "--json"], in: p, timeout: 30)
            async let ch = Self.load([ChangeRecord].self, ["review", "ls", "--json"], in: p, timeout: 60)
            return await (l, ly, ch)
        }
        var l: [Scoped<WorkspaceLine>] = [], ly: [Scoped<LayerInfo>] = [], ch: [Scoped<ChangeRecord>] = []
        var le: [String] = [], lye: [String] = [], che: [String] = []
        for (p, (linesRes, layersRes, changesRes)) in results {
            collect(linesRes, p, &l, &le)
            collect(layersRes, p, &ly, &lye)
            collect(changesRes, p, &ch, &che)
        }
        let order = Dictionary(projects.enumerated().map { ($1.id, $0) }, uniquingKeysWith: { a, _ in a })
        lines = l.sorted {
            let lhsMain = $0.item.name == "main" ? 0 : 1
            let rhsMain = $1.item.name == "main" ? 0 : 1
            return (order[$0.project.id] ?? 0, lhsMain, $0.item.name.lowercased())
                < (order[$1.project.id] ?? 0, rhsMain, $1.item.name.lowercased())
        }
        linesErrors = le.sorted()
        layers = ly.sorted { (order[$0.project.id] ?? 0, $0.item.name) < (order[$1.project.id] ?? 0, $1.item.name) }
        layersErrors = lye.sorted()
        changes = ch.sorted { $0.item.updated_at > $1.item.updated_at }
        changesErrors = che.sorted()
        notifyChanges(ch)
    }

    /// Loads peer identities, paired peers, and configured project remotes.
    func refreshNetwork() async {
        let homeResults = await Self.each(homes) { h in
            async let idRes = Self.load(PeerIdentity.self, ["trust", "id", "--json"], home: h.path, timeout: 30)
            async let peersRes = Self.load([PairedPeer].self, ["trust", "peers", "--json"], home: h.path, timeout: 30)
            return await (idRes, peersRes)
        }
        let projResults = await Self.each(projects) { p in
            await Self.load([String: RemoteConfig].self, ["trust", "remote", "list", "--json"], in: p, timeout: 30)
        }

        var ids: [String: PeerIdentity] = [:]
        var peersMap: [String: [PairedPeer]] = [:]
        var remotesMap: [String: [NamedRemote]] = [:]
        var errs: [String] = []

        for (h, (idRes, peersRes)) in homeResults {
            switch idRes {
            case .success(let ident): ids[h.path] = ident
            case .failure(let e): errs.append("\(h.displayName) identity: \(e.localizedDescription)")
            }
            switch peersRes {
            case .success(let peers): peersMap[h.path] = peers.sorted { $0.displayName.lowercased() < $1.displayName.lowercased() }
            case .failure(let e): errs.append("\(h.displayName) peers: \(e.localizedDescription)")
            }
        }
        for (p, res) in projResults {
            switch res {
            case .success(let dict):
                remotesMap[p.id] = dict.map { NamedRemote(name: $0.key, config: $0.value) }
                    .sorted { ($0.config.priority ?? 50, $0.name) < ($1.config.priority ?? 50, $1.name) }
            case .failure(let e):
                errs.append("\(label(p)) remotes: \(e.localizedDescription)")
            }
        }

        peerIdentities = ids
        pairedPeers = peersMap
        remotes = remotesMap
        networkErrors = errs.sorted()
    }

    private func collect<T>(_ result: Result<[T], Error>, _ p: ProjectRef, _ rows: inout [Scoped<T>], _ errors: inout [String]) {
        switch result {
        case .success(let items): rows += items.map { Scoped(project: p, item: $0) }
        case .failure(let e): errors.append("\(label(p)): \(e.localizedDescription)")
        }
    }

    nonisolated static func each<T, R>(_ items: [T], _ body: @escaping @Sendable (T) async -> R) async -> [(T, R)] {
        await withTaskGroup(of: (Int, R).self) { group in
            for (i, item) in items.enumerated() { group.addTask { (i, await body(item)) } }
            var out: [(Int, R)] = []
            for await r in group { out.append(r) }
            return out.sorted { $0.0 < $1.0 }.map { (items[$0.0], $0.1) }
        }
    }

    nonisolated static func load<T: Decodable>(_ type: T.Type, _ args: [String], in p: ProjectRef, line: String? = nil,
                                               timeout: TimeInterval) async -> Result<T, Error> {
        await load(type, args, home: p.home, project: p.name, line: line, timeout: timeout)
    }

    nonisolated static func load<T: Decodable>(_ type: T.Type, _ args: [String], home: String?, project: String? = nil,
                                               line: String? = nil, timeout: TimeInterval) async -> Result<T, Error> {
        do {
            return .success(try await Layr.json(type, args, home: home, project: project, line: line, timeout: timeout))
        } catch {
            return .failure(error)
        }
    }

    func checkUpdates() async {
        do {
            let r = try await Updates.latest()
            release = r
            releaseError = nil
            if updateAvailable, lastRelease != r.version {
                lastRelease = r.version
                notify("layr \(r.version) is available", "Open Layr to install it.")
            }
        } catch {
            releaseError = error.localizedDescription
        }
    }

    // MARK: actions

    func perform(_ title: String, program: String? = nil, _ args: [String], in targets: [Target] = [Target()],
                 cwd: String? = nil) {
        let commands = targets.map { t in
            program.map { ([$0] + args).joined(separator: " ") } ?? Layr.display(args, home: t.home, project: t.project, line: t.line)
        }
        console = ConsoleRun(title: title, command: commands.joined(separator: "\n"))
        let id = console!.id
        Task {
            var output: [String] = []
            var status: Int32 = 0
            for (target, command) in zip(targets, commands) {
                let result: CommandResult
                if let program {
                    result = await Shell.run(program, args, cwd: cwd, timeout: 3600)
                } else {
                    result = await Layr.run(args, home: target.home, project: target.project, line: target.line, cwd: cwd, timeout: 3600)
                }
                let text = result.combined.isEmpty ? "(no output)" : result.combined
                output.append(targets.count > 1 ? "$ \(command)\n\(text)" : text)
                if !result.ok { status = result.status }
            }
            if console?.id == id {
                console?.output = output.joined(separator: "\n\n")
                console?.status = status
                console?.running = false
            }
            await refresh()
        }
    }

    func perform(_ title: String, _ args: [String], in projects: [ProjectRef]) {
        perform(title, args, in: projects.map { Target($0) })
    }

    func openLog(_ path: String) {
        NSWorkspace.shared.open(URL(fileURLWithPath: path))
    }

    // MARK: notifications

    static func enableNotifications() async -> Bool {
        (try? await UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound])) ?? false
    }

    func notify(_ title: String, _ body: String) {
        guard UserDefaults.standard.object(forKey: Prefs.notify) as? Bool ?? true else { return }
        let content = UNMutableNotificationContent()
        content.title = title
        content.body = body
        UNUserNotificationCenter.current().add(UNNotificationRequest(identifier: UUID().uuidString, content: content, trigger: nil))
    }

    private func notifyChanges(_ items: [Scoped<ChangeRecord>]) {
        let now = Dictionary(items.map { ($0.id, $0.item.status) }, uniquingKeysWith: { a, _ in a })
        defer { seenChanges = now }
        guard let before = seenChanges else { return }
        for scoped in items where before[scoped.id] == "queued" && scoped.item.status != "queued" {
            if scoped.item.status == "merged" {
                notify("Landed into \(scoped.item.targetBranch)", scoped.item.label)
            } else if scoped.item.status == "closed" {
                notify("Closed: \(scoped.item.label)", "Change \(scoped.item.change_id.short) was closed.")
            }
        }
    }

    // MARK: login item

    static var launchAtLogin: Bool {
        get { SMAppService.mainApp.status == .enabled }
        set {
            if newValue { try? SMAppService.mainApp.register() } else { try? SMAppService.mainApp.unregister() }
        }
    }
}
