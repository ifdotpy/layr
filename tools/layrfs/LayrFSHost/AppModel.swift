// The state the windows and the menu bar show, refreshed from the layr CLI on a timer.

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

@MainActor
@Observable
final class AppModel {
    /// The pane the window shows; it opens on the last one (`-pane Queue` on the command line picks one).
    var section: Pane = Pane(rawValue: UserDefaults.standard.string(forKey: "pane") ?? "") ?? .overview {
        didSet { UserDefaults.standard.set(section.rawValue, forKey: "pane") }
    }
    var projects: [Project] = []
    var project: String = UserDefaults.standard.string(forKey: Prefs.project) ?? "" {
        didSet {
            UserDefaults.standard.set(project, forKey: Prefs.project)
            lines = []; disk = [:]; queue = []; overlays = []; remotes = nil
            Task { await refreshProject() }
        }
    }

    var storeVersion: StoreVersion?
    var storeError: String?
    var fsState: ModuleState?
    var jobs: [Job] = []
    var lines: [Line] = []
    var linesError: String?
    var disk: [String: DiskUse] = [:]
    var diskLoading = false
    var overlays: [Overlay] = []
    var overlaysError: String?
    var queue: [QueueEntry] = []
    var queueError: String?
    var remotes: RemoteList?
    var remotesError: String?
    var release: Release?
    var releaseError: String?
    var freeSpace: Int64?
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

    var updateAvailable: Bool {
        guard let release, let have = storeVersion?.binary.version else { return false }
        return Updates.newer(release.version, than: have)
    }

    var myPending: [QueueEntry] { queue.filter { $0.mine && $0.status == "pending" } }
    var myFailedToday: [QueueEntry] {
        queue.filter { $0.mine && $0.status == "failed" && $0.date > Date().addingTimeInterval(-86_400) }
    }

    var issues: [Issue] {
        var out: [Issue] = []
        if !Layr.installed {
            out.append(Issue(level: .error, text: "layr is not installed at \(Layr.binary)", section: .overview))
        }
        if let storeError { out.append(Issue(level: .error, text: "Store: \(storeError)", section: .troubleshoot)) }
        if let s = storeVersion, !s.compatible {
            out.append(Issue(level: .error, text: "The store is \(s.state) with layr \(s.binary.version)", section: .troubleshoot))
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
        if let free = freeSpace, free < 20_000_000_000 {
            out.append(Issue(level: .warning, text: "Only \(free.bytes) free on the store disk", section: .caches))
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
            await refreshProjects()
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
        async let version: Void = refreshStore()
        async let fs: Void = refreshFS()
        async let jobsDone: Void = refreshJobs()
        async let projectDone: Void = refreshProject()
        _ = await (version, fs, jobsDone, projectDone)
        refreshFreeSpace()
    }

    func refreshProjects() async {
        let result = await Layr.run(["projects"])
        projects = Project.parse(result.text).sorted { $0.name < $1.name }
        if project.isEmpty || !projects.contains(where: { $0.name == project }),
           let best = projects.max(by: { $0.lines < $1.lines }) {
            project = best.name
        }
    }

    func refreshStore() async {
        do {
            storeVersion = try await Layr.json(StoreVersion.self, ["store-version", "--json"], timeout: 30)
            storeError = nil
        } catch {
            storeError = error.localizedDescription
        }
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

    func refreshProject() async {
        guard !project.isEmpty else { return }
        async let l: Void = refreshLines()
        async let q: Void = refreshQueue()
        async let o: Void = refreshOverlays()
        async let r: Void = refreshRemotes()
        _ = await (l, q, o, r)
    }

    func refreshLines() async {
        do {
            lines = try await Layr.json([Line].self, ["line", "list", "--json"], project: project, timeout: 60)
                .sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
            linesError = nil
        } catch {
            linesError = error.localizedDescription
        }
        if disk.isEmpty && !diskLoading { Task { await refreshDisk() } }
    }

    func refreshDisk() async {
        guard !diskLoading else { return }
        diskLoading = true
        defer { diskLoading = false }
        if let rows = try? await Layr.json([DiskUse].self, ["du", "--json"], project: project, timeout: 600) {
            disk = Dictionary(rows.map { ($0.path, $0) }, uniquingKeysWith: { a, _ in a })
        }
    }

    func refreshQueue() async {
        do {
            let entries = try await Layr.json([QueueEntry].self, ["queue", "list", "--json"], project: project, timeout: 120)
            queue = entries.sorted { $0.time > $1.time }
            queueError = nil
            notifyQueue(entries)
        } catch {
            queueError = error.localizedDescription
        }
    }

    func refreshOverlays() async {
        do {
            overlays = try await Layr.json([Overlay].self, ["overlay", "list", "--json"], project: project, timeout: 60)
            overlaysError = nil
        } catch {
            overlaysError = error.localizedDescription
        }
    }

    func refreshRemotes() async {
        do {
            remotes = try await Layr.json(RemoteList.self, ["remote", "list", "--json"], project: project, timeout: 120)
            remotesError = nil
        } catch {
            remotesError = error.localizedDescription
        }
    }

    func refreshFreeSpace() {
        let path = Layr.root ?? projects.first.map { ($0.path as NSString).deletingLastPathComponent } ?? Layr.home
        let values = try? URL(fileURLWithPath: path).resourceValues(forKeys: [.volumeAvailableCapacityForImportantUsageKey])
        freeSpace = values?.volumeAvailableCapacityForImportantUsage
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

    /// Runs a command for a person and shows its output in the console sheet; refreshes after it ends.
    func perform(_ title: String, program: String? = nil, _ args: [String], project: String? = nil, cwd: String? = nil) {
        let display = program.map { ([$0] + args).joined(separator: " ") } ?? Layr.display(args, project: project)
        console = ConsoleRun(title: title, command: display)
        let id = console!.id
        Task {
            let result: CommandResult
            if let program {
                result = await Shell.run(program, args, cwd: cwd, timeout: 3600)
            } else {
                result = await Layr.run(args, project: project, cwd: cwd, timeout: 3600)
            }
            if console?.id == id {
                console?.output = result.combined.isEmpty ? "(no output)" : result.combined
                console?.status = result.status
                console?.running = false
            }
            await refresh()
        }
    }

    func requeue(_ entry: QueueEntry, title: String) {
        let remote = UserDefaults.standard.string(forKey: Prefs.remote).flatMap { $0.isEmpty ? nil : $0 } ?? "cloud"
        let project = self.project
        console = ConsoleRun(title: "Queue again", command: Layr.display(
            ["queue", "add", entry.state, "--into", entry.target, "--no-run-queue", "-m", title], project: project)
            + " && " + Layr.display(["push", remote, "--overlay", "main", "--no-cache-sweep"], project: project))
        let id = console!.id
        Task {
            var log = ""
            let add = await Layr.run(["queue", "add", entry.state, "--into", entry.target, "--no-run-queue", "-m", title],
                                     project: project, timeout: 600)
            log += add.combined + "\n"
            var status = add.status
            if add.ok {
                // `--overlay main` names the bottom layer (the code), whatever line the entry goes into.
                let push = await Layr.run(["push", remote, "--overlay", "main", "--no-cache-sweep"],
                                          project: project, timeout: 1800)
                log += push.combined
                status = push.status
            }
            if console?.id == id {
                console?.output = log
                console?.status = status
                console?.running = false
            }
            await refreshQueue()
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
    private func notifyQueue(_ entries: [QueueEntry]) {
        let mine = entries.filter(\.mine)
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
