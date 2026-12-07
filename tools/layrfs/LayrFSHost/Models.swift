// JSON models for the Layr v2.6 CLI (`layr ... --json`).

import Foundation

/// A discovered Layr v2 home directory (`LAYR_HOME`, e.g. `~/.layr` or `/Users/igor/Projects/attar-shared/layr-v2`).
struct FoundHome: Identifiable, Hashable {
    let path: String
    let sources: [String]
    var id: String { path }
    var displayName: String {
        if path == Layr.defaultHome { return "~/.layr" }
        return (path as NSString).lastPathComponent
    }
}

/// A project inside a Layr v2 home.
struct ProjectRef: Identifiable, Hashable {
    let home: String
    let name: String
    var id: String { home + "\n" + name }
    var homeName: String {
        if home == Layr.defaultHome { return "~/.layr" }
        return (home as NSString).lastPathComponent
    }
}

/// A row scoped to one project (workspace, stacked layer, review/queue change).
struct Scoped<T: Identifiable & Hashable>: Identifiable, Hashable where T.ID == String {
    let project: ProjectRef
    let item: T
    var id: String { project.id + "\n" + item.id }
}

/// Output of `layr --home <H> sys doctor --json`.
struct DoctorReport: Decodable, Hashable {
    let git: String?
    let home: String
    let objects_blobs: Int64?
    let objects_bytes: Int64?
    let objects_git: Int64?
    let peer_id: String?
    let peer_name: String?
    let projects: [String]
    let remotes: Int?
    let vfs: String?
}

/// Output of `layr --home <H> daemon status --json` when running.
struct DaemonStatus: Decodable, Hashable {
    struct SyncStatus: Decodable, Hashable {
        let enabled: Bool
        let mode: String?
        let last_sync_at: Int64?
        let last_error: String?
        let cycles: Int64?
        let synced_projects: [String]?
        let dirty_events_seen: Int64?
    }
    struct Live: Decodable, Hashable {
        let mounted_lines: [String]?
        let pid: Int?
        let uring_available: Bool?
        let vfs_backend: String?
        let sync: SyncStatus?
    }
    struct State: Decodable, Hashable {
        let control_addr: String?
        let listen_addr: String?
        let pid: Int?
        let started_at: Int64?
        let uring_available: Bool?
        let vfs_backend: String?
    }
    let live: Live?
    let state: State?

    var running: Bool { live != nil }
    var pid: Int? { live?.pid ?? state?.pid }
    var listenAddr: String? { state?.listen_addr }
    var vfsBackend: String? { live?.vfs_backend ?? state?.vfs_backend }
    var mountedLines: [String] { live?.mounted_lines ?? [] }
}

/// Output of `layr --home <H> sys stats --json`.
struct SysStats: Decodable, Hashable {
    struct ActionCache: Decodable, Hashable {
        let direct_hits: Int64?
        let hits: Int64?
        let misses: Int64?
        let passthroughs: Int64?
        let remote_errors: Int64?
        let remote_hits: Int64?
        let stored_bytes: Int64?
        let stored_entries: Int64?

        var totalHits: Int64 { (hits ?? 0) + (direct_hits ?? 0) + (remote_hits ?? 0) }
        var totalLookups: Int64 { totalHits + (misses ?? 0) }
        var hitRateText: String {
            guard totalLookups > 0 else { return "—" }
            let pct = Double(totalHits) * 100.0 / Double(totalLookups)
            return String(format: "%.0f%%", pct)
        }
    }

    struct CacheEntry: Decodable, Identifiable, Hashable {
        let cache_name: String
        let os: String?
        let arch: String?
        let toolchain: String?
        let commit_oid: String?
        let bytes: Int64?
        let created_at: Int64?
        let last_used_at: Int64?
        let tree_id: String?

        var id: String { "\(cache_name):\(tree_id ?? commit_oid ?? ""):\(created_at ?? 0)" }
        var platform: String {
            [os, arch].compactMap { $0 }.joined(separator: "/")
        }
    }

    struct Caches: Decodable, Hashable {
        let action_cache_bytes: Int64?
        let action_cache_count: Int64?
        let cache_entry_bytes: Int64?
        let cache_entry_count: Int64?
        let total_bytes: Int64?
        let entries: [CacheEntry]?
    }

    let action_cache: ActionCache?
    let rustc_cache: ActionCache?
    let caches: Caches?
}

/// Output item of `layr fork --list --json`.
struct WorkspaceLine: Decodable, Identifiable, Hashable {
    let name: String
    let path: String
    let mount_kind: String?
    let layer_heads: [String: String]?
    let active_epoch: Int?
    let attached_ref: String?
    let change_id: String?
    let dirty_paths: [String]?
    let created_at: Int64?

    var id: String { name }
    var mainHead: String? { layer_heads?["main"] ?? layer_heads?.values.first }
    var dirtyCount: Int { dirty_paths?.count ?? 0 }
    var createdDate: Date? { created_at.map { Date(timeIntervalSince1970: TimeInterval($0)) } }
}

/// Output of `layr status --json`.
struct FileStatus: Decodable, Hashable {
    let path: String
    let layer: String
    let kind: String

    var badge: String {
        switch kind {
        case "Added": "A"
        case "Modified": "M"
        case "Deleted": "D"
        case "Conflicted": "!"
        default: "?"
        }
    }
}

struct StatusReport: Decodable, Hashable {
    let line: String
    let layer_heads: [String: String]
    let changes_by_layer: [String: [FileStatus]]
    let overlaps: [String: [String]]

    var totalChanges: Int { changes_by_layer.values.reduce(0) { $0 + $1.count } }
    var allChanges: [FileStatus] {
        changes_by_layer.keys.sorted().flatMap { changes_by_layer[$0] ?? [] }
    }
    var conflictCount: Int { allChanges.filter { $0.kind == "Conflicted" }.count }
}

/// Output item of `layr layer list --json`.
struct LayerInfo: Decodable, Identifiable, Hashable {
    let name: String
    let visibility: String
    let key_id: String?
    let paths: [String]?
    let created_at: Int64?

    var id: String { name }
    var pathsSummary: String {
        guard let paths, !paths.isEmpty else { return "(default)" }
        return paths.joined(separator: ", ")
    }
}

/// Output item of `layr review ls --json` / `layr land --list-queue --json`.
struct ChangeRecord: Decodable, Identifiable, Hashable {
    let id: String
    let change_id: String
    let target_ref: String
    let head_oid: String
    let expected_target_oid: String?
    let title: String
    let description: String
    let status: String
    let author_peer: String
    let created_at: Int64
    let updated_at: Int64

    var targetBranch: String { target_ref.replacingOccurrences(of: "refs/heads/", with: "") }
    var label: String { title.isEmpty ? "change \(change_id.short)" : title }
    var createdDate: Date { Date(timeIntervalSince1970: TimeInterval(created_at)) }
    var updatedDate: Date { Date(timeIntervalSince1970: TimeInterval(updated_at)) }
}

/// Output of `layr trust id --json`.
struct PeerIdentity: Decodable, Hashable {
    let id: String
    let name: String
    let email: String?
}

/// Output item of `layr trust peers --json`.
struct PairedPeer: Decodable, Identifiable, Hashable {
    let peer_id: String
    let name: String?
    let caps: [String]?
    let added_at: Int64?

    var id: String { peer_id }
    var displayName: String { (name?.isEmpty == false ? name! : peer_id.short) }
    var capsSummary: String { (caps ?? []).sorted().joined(separator: ", ") }
}

/// Value of `layr trust remote list --json` (`[String: RemoteConfig]`).
struct RemoteConfig: Decodable, Hashable {
    let url: String
    let priority: Int?
    let caches: String?
    let layers: [String]?
    let peer_id: String?
    let sync: String?
}

struct NamedRemote: Identifiable, Hashable {
    let name: String
    let config: RemoteConfig
    var id: String { name }
}

extension Int64 {
    var bytes: String { ByteCountFormatter.string(fromByteCount: self, countStyle: .file) }
}

extension Date {
    var ago: String {
        let f = RelativeDateTimeFormatter()
        f.unitsStyle = .short
        return f.localizedString(for: self, relativeTo: Date())
    }
}

func unixSeconds(_ s: Int64?) -> Date? { s.map { Date(timeIntervalSince1970: TimeInterval($0)) } }
