// Caches: the overlays of all projects and the disk use of their lines, like the images and volumes of Docker,
// with layr gc as prune.

import SwiftUI

struct CachesView: View {
    @Environment(AppModel.self) private var model
    @State private var sort = [KeyPathComparator(\DiskRow.unique, order: .reverse)]
    @State private var cleaning: [ProjectRef]?

    var body: some View {
        VSplitView {
            VStack(alignment: .leading, spacing: 0) {
                header("Overlays", detail: "\(model.overlays.count) overlays: caches and files with their own readers")
                ErrorBanners(errors: model.overlaysErrors)
                Table(model.overlays) {
                    TableColumn("Name") { o in Text(o.item.name).lineLimit(1) }
                    TableColumn("Project") { o in Text(model.label(o.project)).foregroundStyle(.secondary) }.width(min: 70, ideal: 110)
                    TableColumn("Kind") { o in Text(o.item.kind ?? "") }.width(min: 50, ideal: 70)
                    TableColumn("Platform") { o in Text(o.item.platform) }.width(min: 80, ideal: 110)
                    TableColumn("Folder") { o in Text(o.item.folder ?? "").font(.system(.body, design: .monospaced)) }
                    TableColumn("Mode") { o in Text(o.item.mode ?? "") }.width(min: 50, ideal: 70)
                    TableColumn("Shown") { o in
                        Image(systemName: o.item.shown == true ? "eye" : "eye.slash").foregroundStyle(.secondary)
                    }
                    .width(50)
                }
            }
            .frame(minHeight: 160)
            VStack(alignment: .leading, spacing: 0) {
                header("Disk use", detail: total)
                Table(rows, sortOrder: $sort) {
                    TableColumn("Line", value: \.line)
                    TableColumn("Project", value: \.projectName) { d in Text(model.label(d.project)).foregroundStyle(.secondary) }
                        .width(min: 70, ideal: 110)
                    TableColumn("Own", value: \.unique) { d in Text(d.unique.bytes).monospacedDigit() }.width(min: 80, ideal: 100)
                    TableColumn("Total", value: \.total) { d in Text(d.total.bytes).monospacedDigit().foregroundStyle(.secondary) }
                        .width(min: 80, ideal: 100)
                    TableColumn("Share") { d in
                        ProgressView(value: Double(d.unique), total: Double(max(maxUnique, 1))).frame(width: 120)
                    }
                    .width(140)
                }
                .contextMenu(forSelectionType: DiskRow.ID.self) { ids in
                    if let path = ids.first.flatMap({ id in model.disk.values.first { $0.id == id }?.item.path }) {
                        Button("Show in Finder") { NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)]) }
                        Button("Copy Path") { copy(path) }
                    }
                }
                Divider()
                HStack {
                    if model.diskLoading { ProgressView().controlSize(.small); Text("Measuring…").foregroundStyle(.secondary) }
                    if let free = model.freeSpace.values.min() { Text("\(free.bytes) free on the disk").foregroundStyle(.secondary) }
                    Spacer()
                    Button("Measure") { Task { await model.refreshDisk() } }.disabled(model.diskLoading)
                    ProjectMenu("Preview Clean Up") { model.perform("layr gc -n", ["gc", "-n"], in: $0) }
                    ProjectMenu("Clean Up") { cleaning = $0 }
                    Menu("More") {
                        ProjectMenu("Repair and Clean Up") { model.perform("layr gc --repair", ["gc", "--repair"], in: $0) }
                        ProjectMenu("Check Overlays (fsck --overlays)") {
                            model.perform("layr fsck --overlays", ["fsck", "--overlays"], in: $0)
                        }
                    }
                    .fixedSize()
                }
                .padding(8)
            }
            .frame(minHeight: 220)
        }
        .navigationTitle("Caches")
        .confirmationDialog(cleaning?.count == 1 ? "Clean up \(cleaning.map { model.label($0[0]) } ?? "")?"
                                : "Clean up \(cleaning?.count ?? 0) projects?",
                            isPresented: Binding(get: { cleaning != nil }, set: { if !$0 { cleaning = nil } })) {
            if let projects = cleaning {
                Button("Clean Up", role: .destructive) { model.perform("layr gc", ["gc"], in: projects) }
            }
        } message: {
            Text("layr gc deletes the states and cache parts that no line, tag or keep holds.")
        }
        .task { if model.disk.isEmpty { await model.refreshDisk() } }
    }

    private var rows: [DiskRow] { model.disk.values.map(DiskRow.init).sorted(using: sort) }
    private var maxUnique: Int64 { model.disk.values.map(\.item.unique).max() ?? 1 }
    private var total: String {
        let own = model.disk.values.map(\.item.unique).reduce(0, +)
        return model.disk.isEmpty ? "" : "\(own.bytes) of own data in \(model.disk.count) lines"
    }

    private func header(_ title: String, detail: String) -> some View {
        HStack(alignment: .firstTextBaseline) {
            Text(title).font(.headline)
            Text(detail).foregroundStyle(.secondary)
            Spacer()
        }
        .padding(.horizontal, 10).padding(.vertical, 8)
    }
}

/// A row of the disk use table.
struct DiskRow: Identifiable {
    let scoped: Scoped<DiskUse>
    var id: String { scoped.id }
    var project: ProjectRef { scoped.project }
    var projectName: String { scoped.project.name + " " + scoped.project.storeName }
    var line: String { scoped.item.line }
    var unique: Int64 { scoped.item.unique }
    var total: Int64 { scoped.item.total }
}
