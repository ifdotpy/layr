// Lines: the folders of all projects of all stores, like the containers of Docker. Each row can open its folder,
// show its changes and history, and be deleted; a new line starts from a revision.

import SwiftUI

struct LinesView: View {
    @Environment(AppModel.self) private var model
    @State private var selection: LineRow.ID?
    @State private var search = ""
    @State private var mineOnly = false
    @State private var creating = false
    @State private var deleting: Scoped<Line>?
    @State private var sort = [KeyPathComparator(\LineRow.name)]

    var body: some View {
        HSplitView {
            VStack(spacing: 0) {
                ErrorBanners(errors: model.linesErrors)
                Table(rows, selection: $selection, sortOrder: $sort) {
                    TableColumn("Line", value: \.name) { r in
                        Text(r.name).fontWeight(r.name == "main" ? .semibold : .regular)
                    }
                    TableColumn("Project", value: \.projectName) { r in Text(model.label(r.line.project)).foregroundStyle(.secondary) }
                        .width(min: 80, ideal: 120)
                    TableColumn("Size", value: \.unique) { r in
                        Text(r.unique > 0 ? r.unique.bytes : (model.diskLoading ? "…" : "")).monospacedDigit()
                    }
                    .width(min: 70, ideal: 90)
                    TableColumn("Total", value: \.total) { r in
                        Text(r.total > 0 ? r.total.bytes : "").monospacedDigit().foregroundStyle(.secondary)
                    }
                    .width(min: 70, ideal: 90)
                    TableColumn("Head", value: \.headShort) { r in
                        Text(r.headShort).font(.system(.body, design: .monospaced))
                    }
                    .width(min: 70, ideal: 80)
                    TableColumn("Owner", value: \.ownerName) { r in Text(r.ownerName) }
                        .width(min: 60, ideal: 80)
                }
                .contextMenu(forSelectionType: LineRow.ID.self) { ids in
                    if let line = model.lines.first(where: { ids.contains($0.id) }) { LineActions(line: line, deleting: $deleting) }
                }
                Divider()
                HStack {
                    Text("\(rows.count) of \(model.lines.count) lines").foregroundStyle(.secondary)
                    if model.diskLoading { ProgressView().controlSize(.small); Text("Sizes…").foregroundStyle(.secondary) }
                    Spacer()
                    Toggle("Mine", isOn: $mineOnly).toggleStyle(.checkbox)
                    Button("Sizes") { Task { await model.refreshDisk() } }.disabled(model.diskLoading)
                    Button("New Line…") { creating = true }
                }
                .padding(8)
            }
            .frame(minWidth: 520)
            Group {
                if let line = model.lines.first(where: { $0.id == selection }) {
                    LineDetail(scoped: line, deleting: $deleting).id(line.id)
                } else {
                    Text("Select a line").foregroundStyle(.secondary).frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .frame(minWidth: 320, idealWidth: 400)
        }
        .searchable(text: $search, prompt: "Filter lines")
        .navigationTitle("Lines")
        .sheet(isPresented: $creating) {
            NewLineSheet(project: model.lines.first(where: { $0.id == selection })?.project ?? model.mainProject)
        }
        .confirmationDialog("Delete line \(deleting?.item.name ?? "")?", isPresented: Binding(get: { deleting != nil }, set: { if !$0 { deleting = nil } })) {
            if let line = deleting {
                Button("Delete", role: .destructive) {
                    model.perform("Delete line \(line.item.name)", ["line", "delete", line.item.name], in: [line.project])
                }
                Button("Delete and Discard Changes", role: .destructive) {
                    model.perform("Delete line \(line.item.name)", ["line", "delete", line.item.name, "--discard"], in: [line.project])
                }
            }
        } message: {
            Text("layr line delete removes the folder. Its saved states stay in the store.")
        }
        .task { if model.lines.isEmpty { await model.refreshLists() } }
    }

    private var rows: [LineRow] {
        model.lines
            .filter {
                search.isEmpty || $0.item.name.localizedCaseInsensitiveContains(search)
                    || model.label($0.project).localizedCaseInsensitiveContains(search)
            }
            .filter { !mineOnly || $0.item.owner == Int(getuid()) }
            .map { LineRow(line: $0, disk: model.disk[$0.item.path]?.item) }
            .sorted(using: sort)
    }
}

struct LineRow: Identifiable {
    let line: Scoped<Line>
    let disk: DiskUse?
    var id: String { line.id }
    var name: String { line.item.name }
    var projectName: String { line.project.name + " " + line.project.storeName }
    var unique: Int64 { disk?.unique ?? 0 }
    var total: Int64 { disk?.total ?? 0 }
    var headShort: String { line.item.head?.short ?? "" }
    var ownerName: String {
        guard let owner = line.item.owner else { return "" }
        if owner == 0 { return "root" }
        return owner == Int(getuid()) ? NSUserName() : String(owner)
    }
}

struct LineActions: View {
    let line: Scoped<Line>
    @Binding var deleting: Scoped<Line>?

    var body: some View {
        Button("Show in Finder") { NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: line.item.path)]) }
        Button("Open in Terminal") { openTerminal(line.item.path) }
        Button("Copy Path") { copy(line.item.path) }
        Button("Copy Head") { copy(line.item.head ?? "") }
        Divider()
        Button("Delete…", role: .destructive) { deleting = line }.disabled(line.item.name == "main")
    }
}

func copy(_ text: String) {
    NSPasteboard.general.clearContents()
    NSPasteboard.general.setString(text, forType: .string)
}

func openTerminal(_ path: String) {
    let url = URL(fileURLWithPath: path)
    if let terminal = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.apple.Terminal") {
        NSWorkspace.shared.open([url], withApplicationAt: terminal, configuration: NSWorkspace.OpenConfiguration())
    }
}

struct LineDetail: View {
    @Environment(AppModel.self) private var model
    let scoped: Scoped<Line>
    @Binding var deleting: Scoped<Line>?
    private var line: Line { scoped.item }
    @State private var status: LineStatus?
    @State private var statusError: String?
    @State private var log = ""

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                Text(line.name).font(.title2.bold())
                Text("Project \(model.label(scoped.project)), store \(scoped.project.store)").foregroundStyle(.secondary)
                Text(line.path).font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
                HStack {
                    Button("Finder") { NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: line.path)]) }
                    Button("Terminal") { openTerminal(line.path) }
                    Button("Copy Path") { copy(line.path) }
                    Spacer()
                    Button("Delete…", role: .destructive) { deleting = scoped }.disabled(line.name == "main")
                }
                if let d = model.disk[line.path]?.item {
                    Text("\(d.unique.bytes) of its own, \(d.total.bytes) in all").foregroundStyle(.secondary)
                }
                GroupBox("Changes") {
                    VStack(alignment: .leading, spacing: 4) {
                        if let s = status {
                            if s.changes == 0 && s.conflicts.isEmpty {
                                Text("No changes since the last save.").foregroundStyle(.secondary)
                            }
                            if !s.conflicts.isEmpty { Text("\(s.conflicts.count) conflicts").foregroundStyle(.red) }
                            ForEach(Array((s.staged + s.unstaged).prefix(40).enumerated()), id: \.offset) { _, c in
                                HStack(spacing: 6) {
                                    Text(c.status ?? "M").font(.system(.caption, design: .monospaced)).frame(width: 14)
                                    Text(c.path).font(.system(.callout, design: .monospaced)).lineLimit(1)
                                }
                            }
                            ForEach(Array(s.untracked.prefix(20).enumerated()), id: \.offset) { _, u in
                                HStack(spacing: 6) {
                                    Text("?").font(.system(.caption, design: .monospaced)).frame(width: 14)
                                    Text(untrackedPath(u)).font(.system(.callout, design: .monospaced)).lineLimit(1)
                                }
                            }
                            let shown = min(s.staged.count + s.unstaged.count, 40) + min(s.untracked.count, 20)
                            if s.changes > shown { Text("and \(s.changes - shown) more").foregroundStyle(.secondary) }
                        } else if let statusError {
                            Text(statusError).foregroundStyle(.red).font(.caption)
                        } else {
                            ProgressView().controlSize(.small)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                GroupBox("History") {
                    Text(log.isEmpty ? "…" : log)
                        .font(.system(.callout, design: .monospaced))
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .textSelection(.enabled)
                }
            }
            .padding(16)
        }
        .task { await load() }
    }

    private func untrackedPath(_ v: JSONValue) -> String {
        if case .object(let o) = v, let p = o["path"] { return p.description }
        return v.description
    }

    private func load() async {
        do {
            // Without overlaps: the overlap radar of a large project takes many seconds.
            status = try await Layr.json(LineStatus.self, ["status", "--json", "--no-overlaps", "--no-ignored"],
                                         root: scoped.project.store, cwd: line.path, timeout: 120)
        } catch {
            statusError = error.localizedDescription
        }
        let r = await Layr.run(["log", "--oneline", "-20"], root: scoped.project.store, cwd: line.path, timeout: 60)
        log = r.ok ? r.text : r.error
    }
}

struct NewLineSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State var project: ProjectRef?
    @State private var name = ""
    @State private var from = "main"

    var body: some View {
        Form {
            Picker("Project", selection: $project) {
                ForEach(model.projects) { p in Text(model.label(p)).tag(Optional(p)) }
            }
            TextField("Name", text: $name)
            TextField("From (line or state)", text: $from)
            Text(Layr.display(["line", "new", name.isEmpty ? "<name>" : name, from], root: project?.store, project: project?.name))
                .font(.system(.caption, design: .monospaced)).foregroundStyle(.secondary)
        }
        .formStyle(.grouped)
        .frame(width: 440)
        .toolbar {
            ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
            ToolbarItem(placement: .confirmationAction) {
                Button("Create") {
                    dismiss()
                    if let project { model.perform("New line \(name)", ["line", "new", name, from], in: [project]) }
                }
                .disabled(project == nil || name.isEmpty || name.contains(" "))
            }
        }
    }
}

struct ErrorBanner: View {
    let text: String
    var body: some View {
        Label(text, systemImage: "exclamationmark.triangle.fill")
            .foregroundStyle(.red)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(8)
            .background(.red.opacity(0.08))
    }
}
