// Overview (Engine, LayrFS, Updates, Homes, Queue & Reviews, Jobs), Menu Bar, and Settings for Layr v2.6.

import FSKit
import SwiftUI

struct Card<Content: View>: View {
    let title: String
    let icon: String
    @ViewBuilder var content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label(title, systemImage: icon).font(.headline)
            content
        }
        .padding(14)
        .frame(maxWidth: .infinity, minHeight: 132, alignment: .topLeading)
        .background(.background.secondary, in: RoundedRectangle(cornerRadius: 10))
    }
}

struct StatusDot: View {
    let ok: Bool?
    var body: some View {
        Circle().fill(ok == nil ? Color.gray : (ok! ? Color.green : Color.red)).frame(width: 9, height: 9)
    }
}

private struct SyncStatusLine: View {
    let sync: DaemonStatus.SyncStatus

    var body: some View {
        if let err = sync.last_error, !err.isEmpty {
            Label("Sync warning: \(err)", systemImage: "exclamationmark.triangle.fill")
                .font(.caption)
                .foregroundStyle(.orange)
                .lineLimit(2)
        } else {
            HStack(spacing: 5) {
                Image(systemName: "arrow.triangle.2.circlepath")
                    .foregroundStyle(.green)
                Text(healthyText)
                    .foregroundStyle(.secondary)
            }
            .font(.caption)
        }
    }

    private var healthyText: String {
        var parts = ["Continuous sync"]
        if let ts = sync.last_sync_at, ts > 0, let dt = unixSeconds(ts) {
            parts.append("Synced \(dt.ago)")
        }
        if let count = sync.synced_projects?.count {
            parts.append("\(count) project(s)")
        }
        return parts.joined(separator: " · ")
    }
}

struct IssueRow: View {
    @Environment(AppModel.self) private var model
    let issue: Issue

    var body: some View {
        Button {
            model.section = issue.section
        } label: {
            Label(issue.text, systemImage: icon).foregroundStyle(color)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .buttonStyle(.plain)
    }

    private var icon: String {
        switch issue.level {
        case .error: "xmark.octagon.fill"
        case .warning: "exclamationmark.triangle.fill"
        case .info: "info.circle.fill"
        }
    }

    private var color: Color {
        switch issue.level {
        case .error: .red
        case .warning: .orange
        case .info: .blue
        }
    }
}

struct OverviewView: View {
    @Environment(AppModel.self) private var model
    @State private var installing = false
    @State private var installMessage: String?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                if model.issues.isEmpty {
                    Label("Everything is running.", systemImage: "checkmark.seal.fill")
                        .font(.title3).foregroundStyle(.green)
                } else {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(model.issues) { IssueRow(issue: $0) }
                    }
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(.background.secondary, in: RoundedRectangle(cornerRadius: 10))
                }
                LazyVGrid(columns: [GridItem(.flexible(), spacing: 16), GridItem(.flexible(), spacing: 16)], spacing: 16) {
                    engine
                    layrfs
                    homesCard
                    updates
                    queue
                    jobs
                }
                if let date = model.lastRefresh {
                    Text("Refreshed \(date.ago)").font(.caption).foregroundStyle(.secondary)
                }
            }
            .padding(20)
        }
        .navigationTitle("Overview")
    }

    private var engine: some View {
        Card(title: "Engine", icon: "engine.combustion") {
            let live = model.activeDaemon
            let running = live != nil || (model.daemonJob?.running ?? false)
            HStack {
                StatusDot(ok: running ? true : (model.daemonJob == nil ? nil : false))
                if let live {
                    let pidText = live.status.pid.map { "pid \($0)" } ?? "running"
                    Text("Daemon running (\(pidText))")
                } else if let d = model.daemonJob {
                    Text("Daemon \(d.stateText) (\(d.label))")
                } else {
                    Text("Daemonless mode (SQLite WAL direct)")
                }
            }
            if let v = model.binaryVersion {
                Text("layr \(v)").font(.callout)
            }
            if let live {
                let meta = [live.status.listenAddr, live.status.vfsBackend].compactMap { $0 }
                if !meta.isEmpty {
                    Text(meta.joined(separator: " · "))
                        .font(.caption).foregroundStyle(.secondary)
                }
                if let sync = live.status.live?.sync, sync.enabled {
                    SyncStatusLine(sync: sync)
                }
            }
            if model.totalCcLookups > 0 || model.totalRustcLookups > 0 {
                Text("cc hits \(model.totalCcHits)/\(model.totalCcLookups) · rustc hits \(model.totalRustcHits)/\(model.totalRustcLookups)")
                    .font(.caption).foregroundStyle(.secondary)
            }
            HStack {
                if let d = model.daemonJob {
                    Button("Restart Daemon") {
                        model.perform("Restart \(d.label)", program: "/bin/launchctl", ["kickstart", "-k", "\(Launchd.domain)/\(d.label)"])
                    }
                }
                Text(Layr.binary).font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
            }
        }
    }

    private var layrfs: some View {
        Card(title: "LayrFS", icon: "externaldrive.connected.to.line.below") {
            HStack {
                StatusDot(ok: model.fsState.map { $0 == .enabled })
                switch model.fsState {
                case .enabled: Text("On. Instant CoW workspaces (`layr fork`) mount via LayrFS.")
                case .disabled: Text("Off. Turn it on in File System Extensions.")
                case .missing: Text("\(moduleID) is not registered. Keep Layr in /Applications.")
                case nil: Text("Checking…")
                }
            }
            if let live = model.activeDaemon, !live.status.mountedLines.isEmpty {
                Text("\(live.status.mountedLines.count) active mount(s)")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Button("Open File System Extensions Settings") {
                _ = FSClient.shared.openFileSystemExtensionsSettings()
            }
        }
    }

    private var updates: some View {
        Card(title: "Software Update", icon: "arrow.down.circle") {
            if let release = model.release {
                if model.updateAvailable {
                    Text("layr \(release.version) is available (you have \(model.binaryVersion ?? "?")).")
                    HStack {
                        Button(installing ? "Updating…" : "Update and Restart") {
                            installing = true
                            installMessage = nil
                            Task {
                                await update(release)
                                installing = false
                            }
                        }
                        .disabled(installing)
                        Link("Release Notes", destination: URL(string: release.html_url)!)
                    }
                } else {
                    Text("layr \(release.version) is the newest release.")
                    Link("Release Notes", destination: URL(string: release.html_url)!)
                }
            } else if let e = model.releaseError {
                Text(e).foregroundStyle(.secondary)
            } else {
                Text("Checking GitHub…").foregroundStyle(.secondary)
            }
            if let installMessage { Text(installMessage).font(.caption).foregroundStyle(.secondary) }
            Button("Check Now") { Task { await model.checkUpdates() } }
        }
    }

    /// One update of everything: the pkg (layr in /usr/local/bin and ~/.local/bin, the daemon, this app), then a
    /// restart of this app. A release without a pkg: `layr sys update`, then a restart of the daemon job.
    private func update(_ release: Release) async {
        guard release.pkg != nil else {
            let r = await Layr.run(["sys", "update"], timeout: 600)
            guard r.ok else { installMessage = r.combined; return }
            if let d = model.daemonJob { _ = await Launchd.run(["kickstart", "-k", "\(Launchd.domain)/\(d.label)"]) }
            installMessage = "layr is updated and the daemon restarted."
            await model.refresh()
            return
        }
        do {
            try await Updates.install(release)
            Updates.relaunch()
        } catch {
            installMessage = error.localizedDescription
        }
    }

    private var homesCard: some View {
        Card(title: model.homes.count == 1 ? "Store" : "Stores", icon: "internaldrive") {
            ForEach(model.homes) { home in
                let projects = model.projects.filter { $0.home == home.path }
                let wsCount = model.lines.filter { $0.project.home == home.path }.count
                VStack(alignment: .leading, spacing: 2) {
                    HStack {
                        if let free = model.freeSpace[home.path] { StatusDot(ok: free >= 20_000_000_000) }
                        Text(home.path).font(.callout).textSelection(.enabled)
                    }
                    Text(homeText(home, projects: projects.count, workspaces: wsCount))
                        .font(.caption).foregroundStyle(.secondary)
                }
            }
            if model.homes.isEmpty { Text("Looking for Layr homes…").foregroundStyle(.secondary) }
            Button("Show Caches & Layers") { model.section = .caches }
        }
    }

    private func homeText(_ home: FoundHome, projects: Int, workspaces: Int) -> String {
        var parts = ["\(projects) project(s)", "\(workspaces) workspace(s)"]
        if let bytes = model.doctors[home.path]?.objects_bytes, bytes > 0 {
            parts.append("pool \(bytes.bytes)")
        }
        if model.daemonStatuses[home.path]?.running == true {
            parts.append("daemon")
        }
        if let free = model.freeSpace[home.path] {
            parts.append("\(free.bytes) free")
        }
        return parts.joined(separator: ", ")
    }

    private var queue: some View {
        Card(title: "Queue & Reviews", icon: "tray.full") {
            Text("\(model.queuedChanges.count) queued, \(model.openChanges.count) open in \(model.projects.count) project(s)")
            if model.mergedChanges.isEmpty {
                Text("No landed review records yet.").foregroundStyle(.secondary)
            } else {
                Text("\(model.mergedChanges.count) landed change(s).").foregroundStyle(.secondary)
            }
            ForEach(model.changesErrors, id: \.self) { Text($0).foregroundStyle(.red).font(.caption) }
            Button("Show Queue & Reviews") { model.section = .queue }
        }
    }

    private var jobs: some View {
        Card(title: "Jobs", icon: "clock.arrow.2.circlepath") {
            let active = model.jobs.filter { $0.movedTo == nil }
            Text("\(active.filter(\.loaded).count) of \(active.count) loaded, \(active.filter(\.running).count) running")
            let failing = model.jobs.filter(\.failing)
            if failing.isEmpty {
                Text("No job failed on its last run.").foregroundStyle(.secondary)
            } else {
                ForEach(failing) { Text("\($0.label): \($0.stateText)").foregroundStyle(.orange) }
            }
            Button("Show Jobs") { model.section = .jobs }
        }
    }
}

struct MenuBarView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Layr").font(.headline)
                Spacer()
                Text(model.binaryVersion ?? "").foregroundStyle(.secondary)
            }
            Divider()
            if model.issues.isEmpty {
                Label("Everything is running.", systemImage: "checkmark.seal.fill").foregroundStyle(.green)
            } else {
                ForEach(model.issues) { issue in
                    IssueRow(issue: issue)
                        .simultaneousGesture(TapGesture().onEnded { show() })
                }
            }
            Divider()
            HStack {
                StatusDot(ok: model.activeDaemon != nil || model.daemonJob?.running == true)
                Text(model.activeDaemon != nil ? "Daemon running" : "Daemonless / Idle")
            }
            if let sync = model.activeDaemon?.status.live?.sync, sync.enabled {
                SyncStatusLine(sync: sync)
            }
            HStack { StatusDot(ok: model.fsState.map { $0 == .enabled }); Text("LayrFS") }
            Text("Workspaces: \(model.lines.count) across \(model.projects.count) project(s)")
            Text("Queue: \(model.queuedChanges.count) queued, \(model.openChanges.count) open")
            if let free = model.freeSpace.values.min() { Text("\(free.bytes) free") }
            Divider()
            HStack {
                Button("Open Layr") { show() }
                Button("Refresh") { Task { await model.refresh() } }
                Spacer()
                Button("Quit") { NSApp.terminate(nil) }
            }
        }
        .padding(12)
        .frame(width: 340)
    }

    private func show() {
        openWindow(id: "main")
        NSApp.activate()
    }
}

struct SettingsView: View {
    @AppStorage(Prefs.layrPath) private var layrPath = ""
    @AppStorage(Prefs.layrRoot) private var layrRoot = ""
    @AppStorage(Prefs.tokenFile) private var tokenFile = ""
    @AppStorage(Prefs.remote) private var remote = "cloud"
    @AppStorage(Prefs.interval) private var interval = 30.0
    @AppStorage(Prefs.notify) private var notify = true
    @State private var login = AppModel.launchAtLogin

    var body: some View {
        Form {
            Section("Layr v2") {
                TextField("layr binary", text: $layrPath, prompt: Text(Layr.binary))
                TextField("Extra home (LAYR_HOME)", text: $layrRoot, prompt: Text("~/.layr"))
                Text("The app automatically discovers ~/.layr and every LAYR_HOME configured in Layr LaunchAgents. Add an extra store path here if needed.")
                    .font(.caption).foregroundStyle(.secondary)
                TextField("Gateway token file", text: $tokenFile, prompt: Text("none"))
                TextField("Default remote", text: $remote)
            }
            Section("App") {
                Stepper("Refresh every \(Int(interval)) s", value: $interval, in: 10...600, step: 10)
                Toggle("Notifications (landed changes, updates)", isOn: $notify)
                    .onChange(of: notify) { _, on in if on { Task { _ = await AppModel.enableNotifications() } } }
                Toggle("Open at login", isOn: $login)
                    .onChange(of: login) { _, on in AppModel.launchAtLogin = on }
            }
        }
        .formStyle(.grouped)
        .frame(width: 520)
        .padding()
    }
}
