// The state the windows and the menu bar show, refreshed from the layr CLI on a timer: the projects of all stores
// that `layr store list` finds, without a choice of store or project.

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
    case overview = "Overview", lines = "Lines", caches = "Caches", queue = "Queue", machines = "Machines",
         jobs = "Jobs", troubleshoot = "Troubleshoot"
    var id: String { rawValue }
    var icon: String {
        switch self {
        case .overview: "gauge.with.dots.needle.33percent"
        case .lines: "point.3.connected.trianglepath.dotted"
        case .caches: "internaldrive"
        case .queue: "tray.full"
        case .machines: "desktopcomputer"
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

/// Where a command of an action runs: a project of a store, or a store alone.
struct Target: Hashable {
    let root: String?
    let project: String?
    init(root: String? = nil, project: String? = nil) { self.root = root; self.project = project }
    init(_ p: ProjectRef) { self.init(root: p.store, project: p.name) }
}

@MainActor
@Observable
final class AppModel {
    /// The pane the window shows; it opens on the last one (`-pane Queue` on the command line picks one).
    var section: Pane = Pane(rawValue: UserDefaults.standard.string(forKey: "pane") ?? "") ?? .overview {
        didSet {
            UserDefaults.standard.set(section.rawValue, forKey: "pane")
            if section == .machines { Task { await refreshRemotes() } }
        }
    }

    /// The stores that layr finds on this Mac (`layr store list`), and the projects of all of them.
    var stores: [FoundStore] = []
    var projects: [ProjectRef] = []
    var storeVersions: [String: StoreVersion] = [:]
    var storeErrors: [String: String] = [:]
    var fsState: ModuleState?
    var jobs: [Job] = []
    var lines: [Scoped<Line>] = []
    var linesErrors: [String] = []
    /// The disk use of each line, by the path of the line.
    var disk: [String: Scoped<DiskUse>] = [:]
    var diskLoading = false
    var overlays: [Scoped<Overlay>] = []
    var overlaysErrors: [String] = []
    var queue: [Scoped<QueueEntry>] = []
    var queueErrors: [String] = []
    /// The remotes and machines of each project, by `ProjectRef.id`; read when the Machines pane shows.
    var remotes: [String: RemoteList] = [:]
    var remotesErrors: [String] = []
    var release: Release?
    var releaseError: String?
    /// The free space on the volume of each store, by the path of the store.
    var freeSpace: [String: Int64] = [:]
    var lastRefresh: Date?
    var refreshing = false
    var console: ConsoleRun?

    private var started = false
    private var promptedFS = false
    private var seenQueue: [String: String]?
    private var lastRelease: String?

    var interval: TimeInterval {
        let v = UserDefaults.standard.double(forKey: Prefs.interval)
        return v >= 10 ? v : 30
    }

    var daemon: Job? { jobs.first { $0.label == "ws.layr.daemon" && $0.movedTo == nil } }

    /// The versions of the store that the daemon serves, else of the first store.
    var storeVersion: StoreVersion? {
        let main = stores.first(where: \.daemon) ?? stores.first
        return main.flatMap { storeVersions[$0.path] } ?? storeVersions.values.first
    }

    var updateAvailable: Bool {
        guard let release, let have = storeVersion?.binary.version else { return false }
        return Updates.newer(release.version, than: have)
    }

    var myPending: [Scoped<QueueEntry>] { queue.filter { $0.item.mine && $0.item.status == "pending" } }
    var myFailedToday: [Scoped<QueueEntry>] {
        queue.filter { $0.item.mine && $0.item.status == "failed" && $0.item.date > Date().addingTimeInterval(-86_400) }
    }

    /// The name of a project, with its store when projects of more than one store show.
    func label(_ p: ProjectRef) -> String {
        Set(projects.map(\.store)).count > 1 ? "\(p.name) (\(p.storeName))" : p.name
    }

    /// The project that most actions start from: the one with the most lines.
    var mainProject: ProjectRef? { projects.max { $0.lines < $1.lines } }

    var issues: [Issue] {
        var out: [Issue] = []
        if !Layr.installed {
            out.append(Issue(level: .error, text: "layr is not installed at \(Layr.binary)", section: .overview))
        }
        for store in stores {
            if let e = storeErrors[store.path] {
                out.append(Issue(level: .error, text: "Store \(store.path): \(e)", section: .troubleshoot))
            } else if let v = storeVersions[store.path], !v.compatible {
                out.append(Issue(level: .error, text: "The store \(store.path) is \(v.state) with layr \(v.binary.version)",
                                 section: .troubleshoot))
            }
        }
        if stores.isEmpty == false && projects.isEmpty {
            out.append(Issue(level: .warning, text: "layr found no project in \(stores.count) stores", section: .overview))
        }
        if let d = daemon, !d.running {
            out.append(Issue(level: .error, text: "The layr daemon is not running (\(d.stateText))", section: .jobs))
        }
        switch fsState {
        case .disabled: out.append(Issue(level: .warning, text: "LayrFS is off: fast lines do not mount", section: .overview))
        case .missing: out.append(Issue(level: .warning, text: "LayrFS is not installed", section: .overview))
        default: break
        }
        for job in jobs where job.failing {
            out.append(Issue(level: .warning, text: "Job \(job.label): \(job.stateText)", section: .jobs))
        }
        if !myFailedToday.isEmpty {
            out.append(Issue(level: .warning, text: "\(myFailedToday.count) of your queue entries failed today", section: .queue))
        }
        for (path, free) in freeSpace.sorted(by: { $0.key < $1.key }) where free < 20_000_000_000 {
            out.append(Issue(level: .warning, text: "Only \(free.bytes) free on the disk of \(path)", section: .caches))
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
        await refreshStores()
        async let fs: Void = refreshFS()
        async let jobsDone: Void = refreshJobs()
        async let lists: Void = refreshLists()
        _ = await (fs, jobsDone, lists)
        if section == .machines { await refreshRemotes() }
    }

    /// The stores (`layr store list`), their versions and free space, and the projects of each (`layr projects`).
    func refreshStores() async {
        var found = ((try? await Layr.json([FoundStore].self, ["store", "list", "--json"], timeout: 30)) ?? []).filter(\.store)
        if found.isEmpty {
            // A layr before `store list`: the store of `Layr.root` alone.
            found = [FoundStore(path: Layr.root ?? Layr.builtinRoot, current: true, store: true, projects: nil, daemon: false,
                                sources: ["LAYR_ROOT"])]
        }
        let results = await Self.each(found) { store in
            async let version = Self.load(StoreVersion.self, ["store-version", "--json"], root: store.path, timeout: 30)
            async let listed = Layr.run(["projects"], root: store.path, timeout: 60)
            return await (version, listed)
        }
        var versions: [String: StoreVersion] = [:], errors: [String: String] = [:], found2: [ProjectRef] = []
        for (store, (version, listed)) in results {
            switch version {
            case .success(let v): versions[store.path] = v
            case .failure(let e): errors[store.path] = e.localizedDescription
            }
            found2 += Project.parse(listed.text).map { ProjectRef(store: store.path, name: $0.name, lines: $0.lines) }
        }
        let order = Dictionary(found.enumerated().map { ($1.path, $0) }, uniquingKeysWith: { a, _ in a })
        stores = found
        storeVersions = versions
        storeErrors = errors
        projects = found2.sorted { (order[$0.store] ?? 0, $0.name) < (order[$1.store] ?? 0, $1.name) }
        var free: [String: Int64] = [:]
        for store in found {
            let values = try? URL(fileURLWithPath: store.path).resourceValues(forKeys: [.volumeAvailableCapacityForImportantUsageKey])
            if let v = values?.volumeAvailableCapacityForImportantUsage { free[store.path] = v }
        }
        freeSpace = free
    }

    func refreshFS() async {
        fsState = try? await moduleState()
        // The pkg opens the app after an install: with LayrFS off, the person turns it on in this pane.
        if fsState == .disabled && !promptedFS {
            promptedFS = true
            _ = FSClient.shared.openFileSystemExtensionsSettings()
        }
    }

    func refreshJobs() async {
        jobs = await Jobs.load()
    }

    /// The lines, the merge queue and the overlays of all projects.
    func refreshLists() async {
        let results = await Self.each(projects) { p in
            async let l = Self.load([Line].self, ["line", "list", "--json"], in: p, timeout: 60)
            async let q = Self.load([QueueEntry].self, ["queue", "list", "--json"], in: p, timeout: 120)
            async let o = Self.load([Overlay].self, ["overlay", "list", "--json"], in: p, timeout: 60)
            return await (l, q, o)
        }
        var l: [Scoped<Line>] = [], q: [Scoped<QueueEntry>] = [], o: [Scoped<Overlay>] = []
        var le: [String] = [], qe: [String] = [], oe: [String] = []
        for (p, (lines, entries, overlays)) in results {
            collect(lines, p, &l, &le)
            collect(entries, p, &q, &qe)
            collect(overlays, p, &o, &oe)
        }
        let order = Dictionary(projects.enumerated().map { ($1.id, $0) }, uniquingKeysWith: { a, _ in a })
        lines = l.sorted {
            (order[$0.project.id] ?? 0, $0.item.name.lowercased()) < (order[$1.project.id] ?? 0, $1.item.name.lowercased())
        }
        linesErrors = le.sorted()
        // A project in two stores (the runner store holds a copy of a project) has one queue: show each entry once,
        // from the store listed first (the daemon's).
        var seen = Set<String>()
        queue = q.sorted { (order[$0.project.id] ?? 0) < (order[$1.project.id] ?? 0) }
            .filter { seen.insert($0.item.id).inserted }
            .sorted { $0.item.time > $1.item.time }
        queueErrors = qe.sorted()
        overlays = o.sorted { (order[$0.project.id] ?? 0, $0.item.name) < (order[$1.project.id] ?? 0, $1.item.name) }
        overlaysErrors = oe.sorted()
        notifyQueue(q)
        if disk.isEmpty && !diskLoading { Task { await refreshDisk() } }
    }

    private func collect<T>(_ result: Result<[T], Error>, _ p: ProjectRef, _ rows: inout [Scoped<T>], _ errors: inout [String]) {
        switch result {
        case .success(let items): rows += items.map { Scoped(project: p, item: $0) }
        case .failure(let e): errors.append("\(label(p)): \(e.localizedDescription)")
        }
    }

    func refreshDisk() async {
        guard !diskLoading else { return }
        diskLoading = true
        defer { diskLoading = false }
        let results = await Self.each(projects) { p in await Self.load([DiskUse].self, ["du", "--json"], in: p, timeout: 600) }
        var rows: [String: Scoped<DiskUse>] = [:]
        for (p, result) in results {
            for d in (try? result.get()) ?? [] { rows[d.path] = Scoped(project: p, item: d) }
        }
        disk = rows
    }

    func refreshRemotes() async {
        let results = await Self.each(projects) { p in await Self.load(RemoteList.self, ["remote", "list", "--json"], in: p, timeout: 120) }
        var lists: [String: RemoteList] = [:], errors: [String] = []
        for (p, result) in results {
            switch result {
            case .success(let list): lists[p.id] = list
            case .failure(let e): errors.append("\(label(p)): \(e.localizedDescription)")
            }
        }
        remotes = lists
        remotesErrors = errors.sorted()
    }

    /// Runs `body` for each item at the same time.
    nonisolated static func each<T, R>(_ items: [T], _ body: @escaping @Sendable (T) async -> R) async -> [(T, R)] {
        await withTaskGroup(of: (Int, R).self) { group in
            for (i, item) in items.enumerated() { group.addTask { (i, await body(item)) } }
            var out: [(Int, R)] = []
            for await r in group { out.append(r) }
            return out.sorted { $0.0 < $1.0 }.map { (items[$0.0], $0.1) }
        }
    }

    nonisolated static func load<T: Decodable>(_ type: T.Type, _ args: [String], in p: ProjectRef, timeout: TimeInterval)
        async -> Result<T, Error> {
        await load(type, args, root: p.store, project: p.name, timeout: timeout)
    }

    nonisolated static func load<T: Decodable>(_ type: T.Type, _ args: [String], root: String?, project: String? = nil,
                                               timeout: TimeInterval) async -> Result<T, Error> {
        do {
            return .success(try await Layr.json(type, args, root: root, project: project, timeout: timeout))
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

    /// Runs a command for a person in each target, one after the other, and shows the output in the console sheet;
    /// refreshes after the last one ends.
    func perform(_ title: String, program: String? = nil, _ args: [String], in targets: [Target] = [Target()],
                 cwd: String? = nil) {
        let commands = targets.map { t in
            program.map { ([$0] + args).joined(separator: " ") } ?? Layr.display(args, root: t.root, project: t.project)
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
                    result = await Layr.run(args, root: target.root, project: target.project, cwd: cwd, timeout: 3600)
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
        perform(title, args, in: projects.map(Target.init))
    }

    func requeue(_ entry: Scoped<QueueEntry>, title: String) {
        let remote = UserDefaults.standard.string(forKey: Prefs.remote).flatMap { $0.isEmpty ? nil : $0 } ?? "cloud"
        let p = entry.project, e = entry.item
        let add = ["queue", "add", e.state, "--into", e.target, "--no-run-queue", "-m", title]
        // `--overlay main` names the bottom layer (the code), whatever line the entry goes into.
        let push = ["push", remote, "--overlay", "main", "--no-cache-sweep"]
        console = ConsoleRun(title: "Queue again", command: Layr.display(add, root: p.store, project: p.name)
            + " && " + Layr.display(push, root: p.store, project: p.name))
        let id = console!.id
        Task {
            var log = ""
            let added = await Layr.run(add, in: p, timeout: 600)
            log += added.combined + "\n"
            var status = added.status
            if added.ok {
                let pushed = await Layr.run(push, in: p, timeout: 1800)
                log += pushed.combined
                status = pushed.status
            }
            if console?.id == id {
                console?.output = log
                console?.status = status
                console?.running = false
            }
            await refreshLists()
        }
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

    /// A notification when one of this person's queue entries is merged or fails.
    private func notifyQueue(_ entries: [Scoped<QueueEntry>]) {
        let mine = entries.map(\.item).filter(\.mine)
        let now = Dictionary(mine.map { ($0.id, $0.status) }, uniquingKeysWith: { a, _ in a })
        defer { seenQueue = now }
        guard let before = seenQueue else { return }
        for entry in mine where before[entry.id] == "pending" && entry.status != "pending" {
            if entry.status == "done" {
                notify("Merged into \(entry.target)", entry.label)
            } else if entry.status == "failed" {
                notify("Failed: \(entry.label)", entry.reason ?? "The entry failed.")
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
