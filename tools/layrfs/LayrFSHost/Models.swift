// The JSON of the layr commands the app reads. Each type takes only the fields the app shows; layr may add fields
// (the schemas allow additional properties), and a missing optional field is nil.

import Foundation

/// Any JSON value, for fields whose type varies (overlay properties).
enum JSONValue: Decodable, Hashable, CustomStringConvertible {
    case string(String), number(Double), bool(Bool), array([JSONValue]), object([String: JSONValue]), null

    init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        if c.decodeNil() { self = .null }
        else if let v = try? c.decode(Bool.self) { self = .bool(v) }
        else if let v = try? c.decode(Double.self) { self = .number(v) }
        else if let v = try? c.decode(String.self) { self = .string(v) }
        else if let v = try? c.decode([JSONValue].self) { self = .array(v) }
        else { self = .object(try c.decode([String: JSONValue].self)) }
    }

    var description: String {
        switch self {
        case .string(let s): s
        case .number(let n): n == n.rounded() ? String(Int64(n)) : String(n)
        case .bool(let b): b ? "yes" : "no"
        case .array(let a): a.map(\.description).joined(separator: ", ")
        case .object(let o): o.keys.sorted().map { "\($0)=\(o[$0]!)" }.joined(separator: " ")
        case .null: ""
        }
    }
}

struct Project: Identifiable, Hashable {
    let name: String
    let lines: Int
    let path: String
    var id: String { name }

    /// `layr projects` prints `<name>\t<n> line(s)\t<path>`.
    static func parse(_ text: String) -> [Project] {
        text.split(separator: "\n").compactMap { row in
            let cols = row.split(separator: "\t").map(String.init)
            guard cols.count >= 3 else { return nil }
            let n = Int(cols[1].split(separator: " ").first ?? "") ?? 0
            return Project(name: cols[0], lines: n, path: cols[2])
        }
    }
}

/// A project of one store. The app shows the projects of all stores that `layr store list` finds.
struct ProjectRef: Identifiable, Hashable {
    let store: String
    let name: String
    let lines: Int
    var id: String { store + "\n" + name }
    /// The folder name of the store, to tell the projects of two stores apart.
    var storeName: String { (store as NSString).lastPathComponent }
}

/// A row of one project: a line, a queue entry, an overlay or the disk use of a line.
struct Scoped<T: Identifiable & Hashable>: Identifiable, Hashable where T.ID == String {
    let project: ProjectRef
    let item: T
    var id: String { project.id + "\n" + item.id }
}

struct Line: Decodable, Identifiable, Hashable {
    let id: String
    let name: String
    let path: String
    let head: String?
    let owner: Int?
    let machine: String?
}

struct DiskUse: Decodable, Identifiable, Hashable {
    let line: String
    let path: String
    let total: Int64
    let unique: Int64
    var id: String { path }
}

struct Change: Decodable, Hashable {
    let path: String
    let status: String?
}

struct LineStatus: Decodable {
    let line: String?
    let head: String?
    let staged: [Change]
    let unstaged: [Change]
    let untracked: [JSONValue]
    let conflicts: [JSONValue]

    var changes: Int { staged.count + unstaged.count + untracked.count }
}

struct QueueEntry: Decodable, Identifiable, Hashable {
    let id: String
    let status: String
    let state: String
    let into: String
    let target_line_name: String?
    let time: Int64
    let title: String?
    let reason: String?
    let attempts: Int?
    let added_by: Int?
    let result: String?
    let change_id: String?

    var date: Date { Date(timeIntervalSince1970: TimeInterval(time) / 1000) }
    var target: String { target_line_name ?? into }
    var mine: Bool { added_by == Int(getuid()) }
    var label: String { title ?? "state \(state.short)" }
}

struct Overlay: Decodable, Identifiable, Hashable {
    let name: String
    let mode: String?
    let kind: String?
    let folder: String?
    let state: String?
    let hidden: Bool?
    let shown: Bool?
    let properties: [String: JSONValue]?
    var id: String { name }
    var platform: String { properties?["platform"]?.description ?? "" }
}

struct Remote: Decodable, Hashable {
    let name: String
    let url: String
}

struct Machine: Decodable, Identifiable, Hashable {
    let id: String
    let name: String
    let key: String?
    let current: Bool
    let trusted: Bool
}

struct Transfer: Decodable, Hashable {
    let direction: String?
    let result: String?
    let time: Int64?
    let bytes_sent: Int64?
    let bytes_received: Int64?
    let states_sent: Int?
    let states_received: Int?
}

struct Copy: Decodable, Identifiable, Hashable {
    let id: String
    let address: String?
    let kind: String?
    let name: String?
    let machine: String?
    let time: Int64?
    let last: Transfer?
}

struct RemoteList: Decodable {
    let remotes: [Remote]
    let machines: [Machine]
    let copies: [Copy]?
}

struct Version: Decodable, Hashable {
    let version: String
    let build: String?
    var text: String { build.map { "\(version) (\($0))" } ?? version }
}

/// A store that `layr store list --json` found: LAYR_ROOT, the default store, or LAYR_ROOT of a launchd job.
struct FoundStore: Decodable, Identifiable, Hashable {
    let path: String
    let current: Bool
    let store: Bool
    let projects: Int?
    let daemon: Bool
    let sources: [String]
    var id: String { path }
}

struct StoreVersion: Decodable {
    let binary: Version
    let store: Version
    let daemon: Version?
    let compatible: Bool
    let state: String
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

func millis(_ ms: Int64?) -> Date? { ms.map { Date(timeIntervalSince1970: TimeInterval($0) / 1000) } }
