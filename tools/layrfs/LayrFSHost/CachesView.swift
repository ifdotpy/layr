// Caches & Layers: stacked access layers (`layr layer list`), `layr-cc` / `layr-rustc` action cache metrics,
// and build cache entries (`layr sys stats --json`) with GC & sweep controls.

import SwiftUI

struct CachesView: View {
    @Environment(AppModel.self) private var model
    @State private var sort = [KeyPathComparator(\CacheRow.bytes, order: .reverse)]
    @State private var cleaning = false

    var body: some View {
        VSplitView {
            VStack(alignment: .leading, spacing: 0) {
                header("Stacked Layers", detail: "\(model.layers.count) layer(s) across \(model.projects.count) project(s)")
                ErrorBanners(errors: model.layersErrors)
                Table(model.layers) {
                    TableColumn("Layer") { l in Text(l.item.name).fontWeight(l.item.name == "main" ? .semibold : .regular) }
                    TableColumn("Project") { l in Text(model.label(l.project)).foregroundStyle(.secondary) }
                        .width(min: 80, ideal: 120)
                    TableColumn("Visibility") { l in
                        Label(l.item.visibility, systemImage: visibilityIcon(l.item.visibility))
                            .foregroundStyle(visibilityColor(l.item.visibility))
                    }
                    .width(min: 80, ideal: 100)
                    TableColumn("Paths") { l in
                        Text(l.item.pathsSummary).font(.system(.callout, design: .monospaced)).foregroundStyle(.secondary)
                    }
                }
            }
            .frame(minHeight: 150)

            VStack(alignment: .leading, spacing: 0) {
                compilerStrip
                Divider()
                header("Build Caches", detail: cacheSummary)
                Table(rows, sortOrder: $sort) {
                    TableColumn("Cache", value: \.name) { c in Text(c.name).lineLimit(1) }
                    TableColumn("Home", value: \.homeName) { c in Text(c.homeName).foregroundStyle(.secondary) }
                        .width(min: 70, ideal: 100)
                    TableColumn("Platform", value: \.platform) { c in Text(c.platform).font(.caption) }
                        .width(min: 85, ideal: 110)
                    TableColumn("Toolchain", value: \.toolchain) { c in
                        Text(c.toolchain).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                    }
                    TableColumn("Size", value: \.bytes) { c in Text(c.bytes.bytes).monospacedDigit() }
                        .width(min: 75, ideal: 95)
                    TableColumn("Commit", value: \.commitShort) { c in
                        Text(c.commitShort).font(.system(.caption, design: .monospaced)).foregroundStyle(.secondary)
                    }
                    .width(min: 75, ideal: 90)
                }
                Divider()
                HStack {
                    if let free = model.freeSpace.values.min() {
                        Text("\(free.bytes) free · Object pools \(model.totalObjectBytes.bytes)")
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("GC Stats") {
                        model.perform("layr sys gc --stats", ["sys", "gc", "--stats"], in: model.homes.map { Target(home: $0.path) })
                    }
                    .disabled(model.homes.isEmpty)
                    Button("Run GC") { cleaning = true }
                        .disabled(model.homes.isEmpty)
                    ProjectMenu("Sweep Caches") {
                        model.perform("layr sys sweep", ["sys", "sweep"], in: $0)
                    }
                }
                .padding(8)
            }
            .frame(minHeight: 240)
        }
        .navigationTitle("Caches & Layers")
        .confirmationDialog("Run mark-and-sweep GC across \(model.homes.count) home(s)?", isPresented: $cleaning) {
            Button("Run GC", role: .destructive) {
                model.perform("layr sys gc", ["sys", "gc"], in: model.homes.map { Target(home: $0.path) })
            }
        } message: {
            Text("layr sys gc deletes unreferenced objects and stale cache entries past their grace window.")
        }
    }

    private var compilerStrip: some View {
        HStack(spacing: 20) {
            let ccBytes = model.sysStats.values.reduce(Int64(0)) { $0 + ($1.action_cache?.stored_bytes ?? 0) }
            let ccEntries = model.sysStats.values.reduce(Int64(0)) { $0 + ($1.action_cache?.stored_entries ?? 0) }
            let rsBytes = model.sysStats.values.reduce(Int64(0)) { $0 + ($1.rustc_cache?.stored_bytes ?? 0) }
            let rsEntries = model.sysStats.values.reduce(Int64(0)) { $0 + ($1.rustc_cache?.stored_entries ?? 0) }

            Label("layr-cc: \(model.totalCcHits)/\(model.totalCcLookups) hits (\(ccEntries) objs, \(ccBytes.bytes))",
                  systemImage: "hammer")
                .font(.callout)
            Label("layr-rustc: \(model.totalRustcHits)/\(model.totalRustcLookups) hits (\(rsEntries) objs, \(rsBytes.bytes))",
                  systemImage: "gearshape.2")
                .font(.callout)
            Spacer()
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 8)
        .background(.background.secondary)
    }

    private var rows: [CacheRow] {
        var out: [CacheRow] = []
        for home in model.homes {
            let entries = model.sysStats[home.path]?.caches?.entries ?? []
            for e in entries {
                out.append(CacheRow(home: home, entry: e))
            }
        }
        return out.sorted(using: sort)
    }

    private var cacheSummary: String {
        "\(rows.count) snapshot(s), \(model.totalCacheBytes.bytes) tracked"
    }

    private func visibilityIcon(_ v: String) -> String {
        switch v.lowercased() {
        case "private": "lock.shield"
        case "git": "arrow.triangle.branch"
        case "asset": "externaldrive.badge.icloud"
        default: "globe"
        }
    }

    private func visibilityColor(_ v: String) -> Color {
        switch v.lowercased() {
        case "private": .purple
        case "git": .blue
        case "asset": .teal
        default: .secondary
        }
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

struct CacheRow: Identifiable {
    let home: FoundHome
    let entry: SysStats.CacheEntry
    var id: String { home.path + "\n" + entry.id }
    var name: String { entry.cache_name }
    var homeName: String { home.displayName }
    var platform: String { entry.platform }
    var toolchain: String { entry.toolchain ?? "" }
    var bytes: Int64 { entry.bytes ?? 0 }
    var commitShort: String { entry.commit_oid?.short ?? "" }
}
