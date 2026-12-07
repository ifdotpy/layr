// Queue & Reviews: merge queue and signed reviews (`layr review ls --json`, `layr land --drain`).

import SwiftUI

struct QueueView: View {
    @Environment(AppModel.self) private var model
    @State private var filter = "queued"
    @State private var search = ""
    @State private var selection: Scoped<ChangeRecord>.ID?

    var body: some View {
        HSplitView {
            VStack(spacing: 0) {
                Picker("", selection: $filter) {
                    Text("Queued (\(count("queued")))").tag("queued")
                    Text("Open (\(count("open")))").tag("open")
                    Text("Merged (\(count("merged")))").tag("merged")
                    Text("All (\(model.changes.count))").tag("all")
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .padding(8)
                ErrorBanners(errors: model.changesErrors)
                Table(rows, selection: $selection) {
                    TableColumn("") { e in StatusIcon(status: e.item.status) }.width(22)
                    TableColumn("Title") { e in Text(e.item.label).lineLimit(1) }
                    TableColumn("Project") { e in Text(model.label(e.project)).foregroundStyle(.secondary) }
                        .width(min: 70, ideal: 110)
                    TableColumn("Target") { e in Text(e.item.targetBranch) }.width(min: 60, ideal: 80)
                    TableColumn("Updated") { e in Text(e.item.updatedDate.ago).foregroundStyle(.secondary) }
                        .width(min: 70, ideal: 95)
                }
                .contextMenu(forSelectionType: Scoped<ChangeRecord>.ID.self) { ids in
                    if let e = model.changes.first(where: { ids.contains($0.id) }) {
                        Button("Copy Change ID") { copy(e.item.change_id) }
                        Button("Copy Head OID") { copy(e.item.head_oid) }
                    }
                }
                Divider()
                HStack {
                    Text("\(rows.count) change(s)").foregroundStyle(.secondary)
                    Spacer()
                    ProjectMenu("Drain Queue") {
                        model.perform("layr land --drain", ["land", "--drain"], in: $0)
                    }
                    ProjectMenu("Drain Speculative") {
                        model.perform("layr land --drain --speculative", ["land", "--drain", "--speculative"], in: $0)
                    }
                }
                .padding(8)
            }
            .frame(minWidth: 520)
            Group {
                if let e = model.changes.first(where: { $0.id == selection }) {
                    QueueDetail(scoped: e).id(e.id)
                } else {
                    Text("Select a change").foregroundStyle(.secondary).frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .frame(minWidth: 340, idealWidth: 420)
        }
        .searchable(text: $search, prompt: "Filter changes")
        .navigationTitle("Queue & Reviews")
    }

    private func count(_ status: String) -> Int {
        model.changes.filter { $0.item.status == status }.count
    }

    private var rows: [Scoped<ChangeRecord>] {
        model.changes
            .filter { filter == "all" || $0.item.status == filter }
            .filter {
                search.isEmpty || $0.item.label.localizedCaseInsensitiveContains(search)
                    || $0.item.change_id.localizedCaseInsensitiveContains(search)
                    || model.label($0.project).localizedCaseInsensitiveContains(search)
            }
    }
}

struct StatusIcon: View {
    let status: String
    var body: some View {
        switch status {
        case "merged": Image(systemName: "checkmark.circle.fill").foregroundStyle(.green)
        case "queued": Image(systemName: "clock").foregroundStyle(.orange)
        case "open": Image(systemName: "circle.dashed").foregroundStyle(.blue)
        case "closed": Image(systemName: "xmark.circle").foregroundStyle(.secondary)
        default: Image(systemName: "circle.dotted").foregroundStyle(.secondary)
        }
    }
}

struct QueueDetail: View {
    @Environment(AppModel.self) private var model
    let scoped: Scoped<ChangeRecord>
    private var entry: ChangeRecord { scoped.item }
    @State private var details = ""

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                HStack(alignment: .top) {
                    StatusIcon(status: entry.status).font(.title2)
                    Text(entry.label).font(.title3.bold()).textSelection(.enabled)
                }
                Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 4) {
                    GridRow { Text("Status").foregroundStyle(.secondary); Text(entry.status) }
                    GridRow { Text("Project").foregroundStyle(.secondary); Text(model.label(scoped.project)) }
                    GridRow { Text("Target").foregroundStyle(.secondary); Text(entry.targetBranch) }
                    GridRow { Text("Author").foregroundStyle(.secondary); Text(entry.author_peer.short).font(.system(.caption, design: .monospaced)) }
                    GridRow { Text("Updated").foregroundStyle(.secondary); Text("\(entry.updatedDate.formatted()) (\(entry.updatedDate.ago))") }
                    GridRow { Text("Change").foregroundStyle(.secondary); Text(entry.change_id).font(.system(.caption, design: .monospaced)).textSelection(.enabled) }
                    GridRow { Text("Head").foregroundStyle(.secondary); Text(entry.head_oid).font(.system(.caption, design: .monospaced)).textSelection(.enabled) }
                }
                if !entry.description.isEmpty {
                    GroupBox("Description") {
                        Text(entry.description).frame(maxWidth: .infinity, alignment: .leading).textSelection(.enabled)
                    }
                }
                HStack {
                    if entry.status == "open" || entry.status == "queued" {
                        Button("Approve") {
                            model.perform("Approve \(entry.change_id.short)", ["review", "approve", entry.id], in: [scoped.project])
                        }
                        Button("Close", role: .destructive) {
                            model.perform("Close \(entry.change_id.short)", ["review", "close", entry.id], in: [scoped.project])
                        }
                    }
                    Button("Copy OID") { copy(entry.head_oid) }
                }
                GroupBox("Review & Attestations") {
                    Text(details.isEmpty ? "…" : details)
                        .font(.system(.caption, design: .monospaced))
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .textSelection(.enabled)
                }
            }
            .padding(16)
        }
        .task {
            let r = await Layr.run(["review", "show", entry.id], in: scoped.project, timeout: 60)
            details = r.ok ? (r.text.isEmpty ? "No details." : r.text) : r.error
        }
    }
}
