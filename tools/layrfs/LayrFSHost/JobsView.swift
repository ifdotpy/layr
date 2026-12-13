// Jobs: launchd agents for Layr on this Mac; Troubleshoot: Layr v2.5 maintenance and diagnostics.

import FSKit
import SwiftUI

struct JobsView: View {
    @Environment(AppModel.self) private var model
    @State private var selection: Job.ID?
    @State private var showMoved = false

    var body: some View {
        HSplitView {
            VStack(spacing: 0) {
                Table(rows, selection: $selection) {
                    TableColumn("") { j in
                        Circle().fill(color(j)).frame(width: 9, height: 9)
                    }
                    .width(16)
                    TableColumn("Job") { j in Text(j.label.replacingOccurrences(of: "ws.layr.", with: "")) }
                    TableColumn("State") { j in Text(j.stateText).foregroundStyle(j.failing ? .orange : .secondary) }
                }
                Divider()
                HStack {
                    Toggle("Show moved jobs", isOn: $showMoved).toggleStyle(.checkbox)
                    Spacer()
                    Button("Open LaunchAgents") { NSWorkspace.shared.open(URL(fileURLWithPath: Jobs.agents)) }
                }
                .padding(8)
            }
            .frame(minWidth: 380)
            Group {
                if let job = model.jobs.first(where: { $0.id == selection }) {
                    JobDetail(job: job).id(job.id)
                } else {
                    Text("Select a job").foregroundStyle(.secondary).frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .frame(minWidth: 420)
        }
        .navigationTitle("Jobs")
    }

    private var rows: [Job] { model.jobs.filter { showMoved || $0.movedTo == nil } }

    private func color(_ j: Job) -> Color {
        if j.movedTo != nil || !j.loaded { return .gray }
        if j.running { return .green }
        return j.failing ? .orange : .blue
    }
}

struct JobDetail: View {
    @Environment(AppModel.self) private var model
    let job: Job
    @State private var logIndex = 0
    @State private var log = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(job.label).font(.title3.bold())
            Text(job.stateText).foregroundStyle(job.failing ? .orange : .secondary)
            Text(job.program).font(.system(.caption, design: .monospaced)).foregroundStyle(.secondary)
                .lineLimit(4).textSelection(.enabled)
            if job.movedTo == nil {
                HStack {
                    if job.loaded {
                        Button("Run Now") { model.perform("Run \(job.label)", program: "/bin/launchctl", ["kickstart", "-k", "\(Launchd.domain)/\(job.label)"]) }
                        Button("Unload") { model.perform("Unload \(job.label)", program: "/bin/launchctl", ["bootout", "\(Launchd.domain)/\(job.label)"]) }
                    } else {
                        Button("Load") { model.perform("Load \(job.label)", program: "/bin/launchctl", ["bootstrap", Launchd.domain, job.plist]) }
                    }
                    Button("Show Plist") { NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: job.plist)]) }
                }
            }
            if job.logs.isEmpty {
                Text("This job names no log file.").foregroundStyle(.secondary)
            } else {
                HStack {
                    Picker("Log", selection: $logIndex) {
                        ForEach(Array(job.logs.enumerated()), id: \.offset) { i, p in Text((p as NSString).lastPathComponent).tag(i) }
                    }
                    .frame(maxWidth: 320)
                    Button("Reload") { load() }
                    Button("Open") { model.openLog(job.logs[logIndex]) }
                }
                ScrollViewReader { proxy in
                    ScrollView {
                        Text(log)
                            .font(.system(.caption, design: .monospaced))
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .textSelection(.enabled)
                            .padding(8)
                        Color.clear.frame(height: 1).id("end")
                    }
                    .background(.background.secondary, in: RoundedRectangle(cornerRadius: 6))
                    .onChange(of: log) { proxy.scrollTo("end") }
                    .onAppear { proxy.scrollTo("end") }
                }
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .onAppear { load() }
        .onChange(of: logIndex) { load() }
    }

    private func load() {
        guard logIndex < job.logs.count else { return }
        log = Jobs.tail(job.logs[logIndex])
    }
}

struct TroubleshootView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                if let d = model.daemonJob {
                    action("Restart daemon (\(d.label))",
                           "Restarts the LaunchAgent serving LayrFS, PeerServer (:7420), and the compiler cache.",
                           "arrow.clockwise.circle") {
                        model.perform("Restart \(d.label)", program: "/bin/launchctl", ["kickstart", "-k", "\(Launchd.domain)/\(d.label)"])
                    }
                }
                action("Run diagnostics (layr sys doctor)",
                       "Checks Git, VFS backend, object pool size, and projects for every discovered LAYR_HOME.",
                       "stethoscope") {
                    model.perform("layr sys doctor", ["sys", "doctor"], in: model.homes.map { Target(home: $0.path) })
                }
                action("Cache & compiler stats (layr sys stats)",
                       "Shows layr-cc, layr-rustc, and build cache hit rates and storage breakdown.",
                       "chart.bar.xaxis") {
                    model.perform("layr sys stats", ["sys", "stats"], in: model.homes.map { Target(home: $0.path) })
                }
                action("Preview garbage collection (layr sys gc --stats)",
                       "Reports reachable vs reclaimable objects without deleting anything.",
                       "trash.circle") {
                    model.perform("layr sys gc --stats", ["sys", "gc", "--stats"], in: model.homes.map { Target(home: $0.path) })
                }
                action("Run garbage collection (layr sys gc)",
                       "Frees unreferenced objects and evicts expired cache snapshots.",
                       "wrench.and.screwdriver") {
                    model.perform("layr sys gc", ["sys", "gc"], in: model.homes.map { Target(home: $0.path) })
                }
                action("Update CLI (layr sys update)",
                       "Checks Layr Cloud / GitHub Releases and updates the installed layr binary.",
                       "arrow.down.circle") {
                    model.perform("layr sys update", ["sys", "update"])
                }
                action("LayrFS settings", "Opens File System Extensions in System Settings.", "gearshape") {
                    _ = FSClient.shared.openFileSystemExtensionsSettings()
                }
                action("Open logs", "Opens ~/Library/Logs, where Layr jobs write logs.", "doc.text.magnifyingglass") {
                    NSWorkspace.shared.open(URL(fileURLWithPath: "\(Layr.home)/Library/Logs"))
                }
                action("Copy diagnostics", "Copies versions, homes, daemon status, issues, and jobs for a bug report.", "doc.on.clipboard") {
                    copy(diagnostics)
                }
            }
            .padding(20)
        }
        .navigationTitle("Troubleshoot")
    }

    private var diagnostics: String {
        var out = [
            "Layr.app \(Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "?")",
            "layr \(model.binaryVersion ?? "?") at \(Layr.binary)",
            "LayrFS \(model.fsState?.rawValue ?? "?")",
            "",
            "Homes:"
        ]
        for home in model.homes {
            let doc = model.doctors[home.path]
            let daemon = model.daemonStatuses[home.path]
            let projs = doc?.projects.joined(separator: ", ") ?? "none"
            let pool = doc?.objects_bytes?.bytes ?? "?"
            let free = model.freeSpace[home.path]?.bytes ?? "?"
            let daemonDesc = daemon?.running == true ? "running (pid \(daemon?.pid ?? 0), \(daemon?.listenAddr ?? "-"))" : "not running"
            out.append("- \(home.path) [\(home.sources.joined(separator: ", "))]: projects=\(projs), pool=\(pool), free=\(free), daemon=\(daemonDesc)")
        }
        out += ["", "Issues:"]
        out += model.issues.isEmpty ? ["- none"] : model.issues.map { "- \($0.text)" }
        out += ["", "Jobs:"] + model.jobs.map { "- \($0.label): \($0.stateText)" }
        return out.joined(separator: "\n")
    }

    private func action(_ title: String, _ detail: String, _ icon: String, run: @escaping () -> Void) -> some View {
        row(title, detail, icon) { Button("Run", action: run) }
    }

    private func row<Run: View>(_ title: String, _ detail: String, _ icon: String, @ViewBuilder run: () -> Run) -> some View {
        HStack(spacing: 12) {
            Image(systemName: icon).font(.title2).frame(width: 32)
            VStack(alignment: .leading) {
                Text(title).font(.headline)
                Text(detail).foregroundStyle(.secondary)
            }
            Spacer()
            run()
        }
        .padding(12)
        .background(.background.secondary, in: RoundedRectangle(cornerRadius: 8))
    }
}
