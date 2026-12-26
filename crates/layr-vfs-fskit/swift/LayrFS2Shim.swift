// LayrFS2Shim.swift - High-performance macOS FSKit v3 adapter over Rust `layr-vfs-fskit` C ABI.
//
// Single FSKit volume per project exposing `/lines/*` and `/runs/*` via `ProjectVfs`:
// - Omits `OpenCloseHandler`, `DataCacheHandler`, and `AccessCheckHandler` so macOS FSKit
//   keeps `open(O_RDONLY)` and `close()` inside the kernel without XPC round-trips.
// - Zero-copy `layr_vfs_read_v2`, bundled-attr `layr_vfs_write_v2`, batch `layr_vfs_readdir_v3`,
//   and single-FFI `create_v2`/`mkdir_v2`/`symlink_v2`/`unlink_v2`/`rmdir_v2`.
// - Race-free `FSItem.tryReclaim` synchronized with lookup/create replies under `tableLock`,
//   per-item atomic `parentIno`, and ARC-retained `ProjectHandleBox` for safe concurrent teardown.

import CryptoKit
import Darwin
import Foundation
import FSKit
import OSLog
import os

private let layrfs2Log = Logger(subsystem: "dev.layr.fshost.fs", category: "layrfs2")

private struct LayrFS2ProjectConfig: Decodable {
    struct Entry: Decodable {
        let name, dir: String
        let layersJSON: String?
        let baselineMtime: Int64?
        let managedLinks: [String: String]?
    }
    let objectsRoot: String; let baselineMtime: Int64?; let lines, runs: [Entry]?
}

/// ARC-owned wrapper around `LayrProjectVfsHandle*` so concurrent shutdown cannot free
/// the native handle while an in-flight FFI call is still executing.
private final class ProjectHandleBox: @unchecked Sendable {
    let raw: OpaquePointer

    init(_ raw: OpaquePointer) {
        self.raw = raw
    }

    deinit {
        _ = layr_vfs_project_stop_control(raw)
        layr_vfs_project_close(raw)
    }
}

final class LayrFS2Item: FSItem, @unchecked Sendable {
    let ino: UInt64
    let fileType: FSItem.ItemType
    private let parentLock: OSAllocatedUnfairLock<UInt64>
    var lookupRefs: UInt64

    init(ino: UInt64, parentIno: UInt64, fileType: FSItem.ItemType, lookupRefs: UInt64) {
        self.ino = ino
        self.parentLock = OSAllocatedUnfairLock(initialState: parentIno)
        self.fileType = fileType
        self.lookupRefs = lookupRefs
        super.init()
    }

    var parentIno: UInt64 {
        get { parentLock.withLock { $0 } }
        set { parentLock.withLock { $0 = newValue } }
    }
}

final class LayrFS2FileSystem: FSUnaryFileSystem, FSUnaryFileSystemOperations, @unchecked Sendable {
    private let volumesLock = OSAllocatedUnfairLock<[String: LayrFS2Volume]>(initialState: [:])

    private static func stableUUID(for path: String) -> UUID {
        let d = Array(Insecure.MD5.hash(data: Data(path.utf8)))
        return UUID(uuid: (d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7],
                           d[8], d[9], d[10], d[11], d[12], d[13], d[14], d[15]))
    }

    func probeResource(resource: FSResource, replyHandler reply: @escaping @Sendable (FSProbeResult?, (any Error)?) -> Void) {
        guard let r = resource as? FSPathURLResource else { reply(.notRecognized, nil); return }
        var isDir: ObjCBool = false
        guard FileManager.default.fileExists(atPath: r.url.path, isDirectory: &isDir), isDir.boolValue else {
            reply(.notRecognized, nil); return
        }
        let name = r.url.lastPathComponent.isEmpty ? "layrfs" : r.url.lastPathComponent
        reply(.usable(name: name, containerID: FSContainerIdentifier(uuid: Self.stableUUID(for: r.url.path))), nil)
    }

    func loadResource(resource: FSResource, options: FSTaskOptions,
                      replyHandler reply: @escaping @Sendable (FSVolume?, (any Error)?) -> Void) {
        guard let r = resource as? FSPathURLResource else { reply(nil, fs_errorForPOSIXError(EINVAL)); return }
        let readOnly = !r.isWritable || options.taskOptions.contains("--rdonly") || options.taskOptions.contains("-r")
        do {
            let vol = try LayrFS2Volume(resource: r, readOnly: readOnly, volumeID: Self.stableUUID(for: r.url.path))
            volumesLock.withLock { $0[r.url.path] = vol }
            containerStatus = .ready
            reply(vol, nil)
        } catch {
            reply(nil, error)
        }
    }

    func unloadResource(resource: FSResource, options: FSTaskOptions,
                        replyHandler reply: @escaping @Sendable ((any Error)?) -> Void) {
        if let r = resource as? FSPathURLResource {
            let vol = volumesLock.withLock { $0.removeValue(forKey: r.url.path) }
            vol?.closeHandle()
        }
        reply(nil)
    }

    func didFinishLoading() {}
}

final class LayrFS2Volume: FSVolume, FSVolume.Handler, FSVolume.PathConfOperations,
    FSVolume.ReadWriteHandler, FSVolume.XattrHandler, @unchecked Sendable
{
    private let resource: FSPathURLResource
    private let readOnly: Bool
    private let handleLock = OSAllocatedUnfairLock<ProjectHandleBox?>(initialState: nil)
    private let tableLock = OSAllocatedUnfairLock<Void>(initialState: ())
    private var items: [UInt64: LayrFS2Item] = [:]
    private let rootItem: LayrFS2Item

    init(resource: FSPathURLResource, readOnly: Bool, volumeID: UUID) throws {
        self.resource = resource
        self.readOnly = readOnly
        let manifestURL = resource.url.appendingPathComponent("layrfs2-project.json")
        let cfg: LayrFS2ProjectConfig? = FileManager.default.fileExists(atPath: manifestURL.path)
            ? try JSONDecoder().decode(LayrFS2ProjectConfig.self, from: try Data(contentsOf: manifestURL))
            : nil

        let objectsRoot = cfg?.objectsRoot ?? resource.url.appendingPathComponent("objects").path
        let baseline = cfg?.baselineMtime ?? Int64(Date().timeIntervalSince1970)
        guard layr_vfs_abi_version() == LAYR_VFS_ABI_VERSION else {
            layrfs2Log.error("liblayr_vfs_fskit ABI \(layr_vfs_abi_version()) does not match the shim's \(LAYR_VFS_ABI_VERSION)")
            throw fs_errorForPOSIXError(EPROTO)
        }
        guard let h = layr_vfs_project_open(objectsRoot, resource.url.path, baseline) else {
            layrfs2Log.error("layr_vfs_project_open failed objectsRoot=\(objectsRoot, privacy: .public) project=\(resource.url.path, privacy: .public)")
            throw fs_errorForPOSIXError(EIO)
        }
        let box = ProjectHandleBox(h)
        for line in cfg?.lines ?? [] {
            let rc = layr_vfs_add_line(box.raw, line.name, line.dir, line.layersJSON ?? "[]", line.baselineMtime ?? baseline)
            if rc < 0 {
                layrfs2Log.error("layr_vfs_add_line failed line=\(line.name, privacy: .public) rc=\(rc)")
                throw fs_errorForPOSIXError(-rc)
            }
            for (rel, target) in line.managedLinks ?? [:] {
                let lrc = layr_vfs_set_managed_link(box.raw, line.name, rel, target)
                if lrc < 0 {
                    layrfs2Log.error("layr_vfs_set_managed_link failed line=\(line.name, privacy: .public) rel=\(rel, privacy: .public) rc=\(lrc)")
                    throw fs_errorForPOSIXError(-lrc)
                }
            }
        }
        for run in cfg?.runs ?? [] {
            let rc = layr_vfs_add_run(box.raw, run.name, run.dir, run.layersJSON ?? "[]", run.baselineMtime ?? baseline)
            if rc < 0 {
                layrfs2Log.error("layr_vfs_add_run failed run=\(run.name, privacy: .public) rc=\(rc)")
                throw fs_errorForPOSIXError(-rc)
            }
        }

        self.rootItem = LayrFS2Item(ino: LAYR_VFS_PROJECT_ROOT_INO, parentIno: LAYR_VFS_PROJECT_ROOT_INO, fileType: .directory, lookupRefs: 0)
        let name = resource.url.lastPathComponent.isEmpty ? "layrfs" : resource.url.lastPathComponent
        super.init(volumeID: FSVolume.Identifier(uuid: volumeID), volumeName: FSFileName(string: name))
        self.handleLock.withLock { $0 = box }
        self.tableLock.lock(); self.items[LAYR_VFS_PROJECT_ROOT_INO] = self.rootItem; self.tableLock.unlock()

        let sockPath = resource.url.appendingPathComponent("layrfs2.sock").path
        let ctrlRC = layr_vfs_project_start_control(box.raw, sockPath)
        if ctrlRC < 0 {
            layrfs2Log.error("layr_vfs_project_start_control failed sock=\(sockPath, privacy: .public) rc=\(ctrlRC)")
            self.handleLock.withLock { $0 = nil }
            throw fs_errorForPOSIXError(-ctrlRC)
        }
    }

    deinit { closeHandle() }

    func closeHandle() {
        let old = handleLock.withLock { box -> ProjectHandleBox? in
            let prev = box; box = nil; return prev
        }
        if let old {
            _ = layr_vfs_project_stop_control(old.raw)
        }
        tableLock.lock()
        items.removeAll()
        tableLock.unlock()
    }

    // MARK: - Helpers

    @inline(__always)
    private func respond<R>(_ reply: @escaping @Sendable (R?, (any Error)?) -> Void, _ body: () throws -> R?) {
        do {
            guard let res = try body() else { throw fs_errorForPOSIXError(EIO) }
            reply(res, nil)
        } catch {
            reply(nil, error)
        }
    }

    @inline(__always)
    private func withHandle<R>(_ body: (OpaquePointer) throws -> R) throws -> R {
        guard let box = handleLock.withLock({ $0 }) else { throw fs_errorForPOSIXError(ESTALE) }
        return try withExtendedLifetime(box) { try body(box.raw) }
    }

    @inline(__always)
    private func requireWritable() throws { if readOnly { throw fs_errorForPOSIXError(EROFS) } }

    @inline(__always)
    private func castItem(_ item: FSItem) throws -> LayrFS2Item {
        guard let it = item as? LayrFS2Item else { throw fs_errorForPOSIXError(EINVAL) }
        return it
    }

    @inline(__always)
    private func withValidatedNameBytes<R>(_ name: FSFileName, _ body: (UnsafePointer<CChar>?, Int) throws -> R) throws -> R {
        let data = name.data
        guard !data.isEmpty else { throw fs_errorForPOSIXError(EILSEQ) }
        return try data.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { throw fs_errorForPOSIXError(EILSEQ) }
            if memchr(base, Int32(0x2f), raw.count) != nil { throw fs_errorForPOSIXError(EILSEQ) }
            return try body(base.assumingMemoryBound(to: CChar.self), raw.count)
        }
    }

    @inline(__always)
    private func withXattrNameBytes<R>(_ name: FSFileName, _ body: (UnsafePointer<CChar>?, Int) throws -> R) throws -> R {
        let data = name.data
        guard !data.isEmpty else { throw fs_errorForPOSIXError(EINVAL) }
        return try data.withUnsafeBytes { raw in
            try body(raw.baseAddress?.assumingMemoryBound(to: CChar.self), raw.count)
        }
    }

    @inline(__always)
    private func checkRC(_ rc: Int32) throws { if rc < 0 { throw fs_errorForPOSIXError(-rc) } }

    @inline(__always)
    private func fsID(_ ino: UInt64) -> FSItem.Identifier {
        ino == LAYR_VFS_PROJECT_ROOT_INO ? .rootDirectory : (FSItem.Identifier(rawValue: ino) ?? .invalid)
    }

    @inline(__always)
    private func itemType(_ t: UInt32) -> FSItem.ItemType {
        switch t {
        case LAYR_VFS_TYPE_REGULAR: return .file
        case LAYR_VFS_TYPE_DIRECTORY: return .directory
        case LAYR_VFS_TYPE_SYMLINK: return .symlink
        default: return .unknown
        }
    }

    @inline(__always)
    private func toAttributes(_ c: LayrVfsAttr, parentIno: UInt64) -> FSItem.Attributes {
        let a = FSItem.Attributes()
        a.type = itemType(c.file_type); a.mode = c.posix_mode; a.uid = c.uid; a.gid = c.gid
        a.linkCount = c.nlink; a.flags = 0; a.size = c.size
        a.allocSize = c.blocks.multipliedReportingOverflow(by: 512).partialValue
        a.fileID = fsID(c.ino)
        a.parentID = c.ino == LAYR_VFS_PROJECT_ROOT_INO ? .parentOfRoot : fsID(parentIno)
        a.supportsLimitedXAttrs = false; a.inhibitKernelOffloadedIO = false
        let mt = timespec(tv_sec: Int(c.mtime_sec), tv_nsec: Int(c.mtime_nsec))
        a.modifyTime = mt; a.birthTime = mt
        a.changeTime = timespec(tv_sec: Int(c.ctime_sec), tv_nsec: Int(c.ctime_nsec))
        a.accessTime = timespec(tv_sec: Int(c.atime_sec), tv_nsec: 0)
        return a
    }

    private func fetchAttr(_ h: OpaquePointer, ino: UInt64) throws -> LayrVfsAttr {
        var out = LayrVfsAttr(); try checkRC(layr_vfs_getattr(h, ino, &out)); return out
    }

    /// Caller MUST hold `tableLock` until the reply handler publishes the returned item to FSKit,
    /// synchronizing item publication with `reclaimItem`'s `tryReclaim` (per `FSItem.h`).
    private func internItemLocked(attr: LayrVfsAttr, parentIno: UInt64, addRef: UInt64) -> LayrFS2Item {
        if let existing = items[attr.ino] {
            existing.parentIno = parentIno
            existing.lookupRefs &+= addRef
            return existing
        }
        let item = LayrFS2Item(ino: attr.ino, parentIno: parentIno, fileType: itemType(attr.file_type), lookupRefs: addRef)
        items[attr.ino] = item
        return item
    }

    // MARK: - PathConfOperations & Volume Lifecycle

    var maximumLinkCount: Int { 1 }
    var maximumNameLength: Int { 255 }
    var restrictsOwnershipChanges: Bool { true }
    var truncatesLongNames: Bool { false }
    var maximumFileSizeInBits: Int { 64 }
    var maximumXattrSize: Int { Int(LAYR_VFS_XATTR_MAX_VALUE_LEN) }
    var enableOpenUnlinkEmulation: Bool { false }

    var supportedVolumeCapabilities: FSVolume.SupportedCapabilities {
        let c = FSVolume.SupportedCapabilities()
        c.supportsPersistentObjectIDs = true; c.supportsSymbolicLinks = true; c.supportsHardLinks = false
        c.supportsSparseFiles = true; c.supportsFastStatFS = true; c.supports2TBFiles = true
        c.supports64BitObjectIDs = true; c.supportsHiddenFiles = true; c.caseFormat = .sensitive
        return c
    }

    var volumeStatistics: FSStatFSResult {
        let r = FSStatFSResult(fileSystemTypeName: "layrfs")
        _ = try? withHandle { h in
            var st = LayrVfsStatFs()
            if layr_vfs_statfs(h, &st) == 0 {
                let bs = UInt64(max(st.bsize, 4096))
                let used = st.blocks >= st.bfree ? st.blocks - st.bfree : 0
                r.blockSize = Int(bs); r.ioSize = Int(max(st.frsize, 4096))
                r.totalBlocks = st.blocks; r.availableBlocks = st.bavail; r.freeBlocks = st.bfree; r.usedBlocks = used
                r.totalBytes = st.blocks.multipliedReportingOverflow(by: bs).partialValue
                r.availableBytes = st.bavail.multipliedReportingOverflow(by: bs).partialValue
                r.freeBytes = st.bfree.multipliedReportingOverflow(by: bs).partialValue
                r.usedBytes = used.multipliedReportingOverflow(by: bs).partialValue
                r.totalFiles = st.files; r.freeFiles = st.ffree
            }
        }
        return r
    }

    func activateVolume(options: FSTaskOptions, replyHandler reply: @escaping @Sendable (FSActivateResult?, (any Error)?) -> Void) {
        respond(reply) { FSActivateResult(rootItem: rootItem) }
    }
    func deactivateVolume(options: FSDeactivateOptions, replyHandler reply: @escaping @Sendable ((any Error)?) -> Void) {
        closeHandle(); reply(nil)
    }
    func mount(options: FSTaskOptions, replyHandler reply: @escaping @Sendable ((any Error)?) -> Void) { reply(nil) }
    func unmount(replyHandler reply: @escaping @Sendable () -> Void) { reply() }
    func synchronize(flags: FSSyncFlags, replyHandler reply: @escaping @Sendable ((any Error)?) -> Void) { reply(nil) }

    // MARK: - Item Operations

    func lookupItem(named name: FSFileName, in directory: FSItem, context: FSContext,
                    replyHandler reply: @escaping @Sendable (FSLookupItemResult?, (any Error)?) -> Void) {
        do {
            let dir = try castItem(directory)
            let data = name.data
            if (data.count == 1 && data[0] == 0x2e) || (data.count == 2 && data[0] == 0x2e && data[1] == 0x2e) {
                let isDot = data.count == 1
                let targetIno = isDot ? dir.ino : dir.parentIno
                let attr = try withHandle { h in try fetchAttr(h, ino: targetIno) }
                tableLock.lock()
                let found: LayrFS2Item
                if isDot {
                    found = dir
                } else if let existing = items[targetIno] {
                    found = existing
                } else {
                    tableLock.unlock()
                    throw fs_errorForPOSIXError(ESTALE)
                }
                let res = FSLookupItemResult(foundItem: found, itemName: name, itemAttributes: toAttributes(attr, parentIno: found.parentIno))
                reply(res, nil)
                tableLock.unlock()
                return
            }
            var attr = LayrVfsAttr()
            try withHandle { h in
                try withValidatedNameBytes(name) { ptr, len in try checkRC(layr_vfs_lookup(h, dir.ino, ptr, len, &attr)) }
            }
            tableLock.lock()
            let found = internItemLocked(attr: attr, parentIno: dir.ino, addRef: 1)
            let res = FSLookupItemResult(foundItem: found, itemName: name, itemAttributes: toAttributes(attr, parentIno: dir.ino))
            reply(res, nil)
            tableLock.unlock()
        } catch {
            reply(nil, error)
        }
    }

    func reclaimItem(_ item: FSItem, replyHandler reply: @escaping @Sendable ((any Error)?) -> Void) {
        guard let it = item as? LayrFS2Item, it.ino != LAYR_VFS_PROJECT_ROOT_INO else { reply(nil); return }
        var refs: UInt64 = 0
        tableLock.lock()
        let reclaimed = it.tryReclaim {
            refs = it.lookupRefs
            it.lookupRefs = 0
            if self.items[it.ino] === it { self.items.removeValue(forKey: it.ino) }
        }
        tableLock.unlock()
        if reclaimed, refs > 0 {
            _ = try? withHandle { h in _ = layr_vfs_reclaim(h, it.ino, refs) }
        }
        reply(nil)
    }

    func getAttributes(_ desiredAttributes: FSItem.GetAttributesRequest, of item: FSItem, context: FSContext,
                       replyHandler reply: @escaping @Sendable (FSGetAttributesResult?, (any Error)?) -> Void) {
        respond(reply) {
            let it = try castItem(item)
            let attr = try withHandle { h in try fetchAttr(h, ino: it.ino) }
            return FSGetAttributesResult(attributes: toAttributes(attr, parentIno: it.parentIno))
        }
    }

    func setAttributes(_ newAttributes: FSItem.SetAttributesRequest, on item: FSItem, context: FSContext,
                       replyHandler reply: @escaping @Sendable (FSSetAttributesResult?, (any Error)?) -> Void) {
        respond(reply) {
            try requireWritable(); let it = try castItem(item)
            var req = LayrVfsSetAttr(); var consumed: FSItem.Attribute = []
            if newAttributes.isValid(.mode) { req.valid_mask |= LAYR_VFS_SETATTR_MODE; req.mode = newAttributes.mode & 0o7777; consumed.insert(.mode) }
            if newAttributes.isValid(.size) && it.fileType == .file { req.valid_mask |= LAYR_VFS_SETATTR_SIZE; req.size = newAttributes.size; consumed.insert(.size) }
            if newAttributes.isValid(.modifyTime) {
                req.valid_mask |= LAYR_VFS_SETATTR_MTIME
                req.mtime_sec = Int64(newAttributes.modifyTime.tv_sec); req.mtime_nsec = UInt32(max(0, newAttributes.modifyTime.tv_nsec))
                consumed.insert(.modifyTime)
            }
            if newAttributes.isValid(.accessTime) { req.valid_mask |= LAYR_VFS_SETATTR_ATIME; req.atime_sec = Int64(newAttributes.accessTime.tv_sec); consumed.insert(.accessTime) }
            var out = LayrVfsAttr()
            try withHandle { h in try checkRC(layr_vfs_setattr(h, it.ino, &req, &out)) }
            newAttributes.consumedAttributes = consumed
            return FSSetAttributesResult(attributes: toAttributes(out, parentIno: it.parentIno), freeSpace: .noUpdate)
        }
    }

    func createItem(named name: FSFileName, type: FSItem.ItemType, in directory: FSItem,
                    attributes newAttributes: FSItem.SetAttributesRequest, context: FSContext,
                    replyHandler reply: @escaping @Sendable (FSCreateItemResult?, (any Error)?) -> Void) {
        do {
            try requireWritable(); let dir = try castItem(directory)
            let mode: UInt32 = newAttributes.isValid(.mode) ? (newAttributes.mode & 0o7777) : (type == .directory ? 0o755 : 0o644)
            var attr = LayrVfsAttr()
            var dirAttr = LayrVfsAttr()
            try withHandle { h in
                try withValidatedNameBytes(name) { ptr, len in
                    switch type {
                    case .file: try checkRC(layr_vfs_create_v2(h, dir.ino, ptr, len, mode, &attr, &dirAttr))
                    case .directory: try checkRC(layr_vfs_mkdir_v2(h, dir.ino, ptr, len, mode, &attr, &dirAttr))
                    default: throw fs_errorForPOSIXError(ENOTSUP)
                    }
                }
            }
            newAttributes.consumedAttributes = newAttributes.isValid(.mode) ? [.mode] : []
            tableLock.lock()
            let created = internItemLocked(attr: attr, parentIno: dir.ino, addRef: 1)
            let res = FSCreateItemResult(
                newItem: created, newItemName: name,
                newItemAttributes: toAttributes(attr, parentIno: dir.ino),
                directoryAttributes: toAttributes(dirAttr, parentIno: dir.parentIno), freeSpace: .noUpdate
            )
            reply(res, nil)
            tableLock.unlock()
        } catch {
            reply(nil, error)
        }
    }

    func createSymbolicLink(named name: FSFileName, in directory: FSItem, attributes newAttributes: FSItem.SetAttributesRequest,
                            linkContents contents: FSFileName, context: FSContext,
                            replyHandler reply: @escaping @Sendable (FSCreateSymlinkResult?, (any Error)?) -> Void) {
        do {
            try requireWritable(); let dir = try castItem(directory)
            var attr = LayrVfsAttr()
            var dirAttr = LayrVfsAttr()
            try withHandle { h in
                try withValidatedNameBytes(name) { nPtr, nLen in
                    try contents.data.withUnsafeBytes { tRaw in
                        try checkRC(layr_vfs_symlink_v2(h, dir.ino, nPtr, nLen, tRaw.baseAddress?.assumingMemoryBound(to: CChar.self), tRaw.count, &attr, &dirAttr))
                    }
                }
            }
            tableLock.lock()
            let created = internItemLocked(attr: attr, parentIno: dir.ino, addRef: 1)
            let res = FSCreateSymlinkResult(
                newItem: created, newItemName: name,
                newItemAttributes: toAttributes(attr, parentIno: dir.ino),
                directoryAttributes: toAttributes(dirAttr, parentIno: dir.parentIno), freeSpace: .noUpdate
            )
            reply(res, nil)
            tableLock.unlock()
        } catch {
            reply(nil, error)
        }
    }

    func createLink(to item: FSItem, named name: FSFileName, in directory: FSItem, context: FSContext,
                    replyHandler reply: @escaping @Sendable (FSCreateLinkResult?, (any Error)?) -> Void) {
        reply(nil, fs_errorForPOSIXError(ENOTSUP))
    }

    func renameItem(_ item: FSItem, inDirectory sourceDirectory: FSItem, named sourceName: FSFileName,
                    to destinationName: FSFileName, inDirectory destinationDirectory: FSItem, overItem: FSItem?,
                    context: FSContext, replyHandler reply: @escaping @Sendable (FSRenameItemResult?, (any Error)?) -> Void) {
        respond(reply) {
            try requireWritable()
            let it = try castItem(item); let src = try castItem(sourceDirectory); let dst = try castItem(destinationDirectory)
            return try withHandle { h in
                let overPre = try overItem.map { try castItem($0) }.flatMap { try? fetchAttr(h, ino: $0.ino) }
                try withValidatedNameBytes(sourceName) { sPtr, sLen in
                    try withValidatedNameBytes(destinationName) { dPtr, dLen in
                        try checkRC(layr_vfs_rename(h, src.ino, sPtr, sLen, dst.ino, dPtr, dLen, 0))
                    }
                }
                it.parentIno = dst.ino
                let movedAttr = try fetchAttr(h, ino: it.ino)
                let srcAttr = try fetchAttr(h, ino: src.ino)
                let dstAttr = src === dst ? srcAttr : try fetchAttr(h, ino: dst.ino)
                var overAttrs: FSItem.Attributes? = nil
                if var op = overPre { op.nlink = 0; overAttrs = toAttributes(op, parentIno: dst.ino) }
                return FSRenameItemResult(
                    newName: destinationName, renamedItemAttributes: toAttributes(movedAttr, parentIno: dst.ino),
                    sourceDirectoryAttributes: toAttributes(srcAttr, parentIno: src.parentIno),
                    destinationDirectoryAttributes: toAttributes(dstAttr, parentIno: dst.parentIno),
                    overItemAttributes: overAttrs, freeSpace: .noUpdate
                )
            }
        }
    }

    func removeItem(_ item: FSItem, named name: FSFileName, from directory: FSItem, context: FSContext,
                    replyHandler reply: @escaping @Sendable (FSRemoveItemResult?, (any Error)?) -> Void) {
        respond(reply) {
            try requireWritable()
            let it = try castItem(item); let dir = try castItem(directory)
            var removedAttr = LayrVfsAttr()
            var dirAttr = LayrVfsAttr()
            try withHandle { h in
                try withValidatedNameBytes(name) { ptr, len in
                    let rc = it.fileType == .directory
                        ? layr_vfs_rmdir_v2(h, dir.ino, ptr, len, &removedAttr, &dirAttr)
                        : layr_vfs_unlink_v2(h, dir.ino, ptr, len, &removedAttr, &dirAttr)
                    try checkRC(rc)
                }
            }
            return FSRemoveItemResult(
                itemAttributes: toAttributes(removedAttr, parentIno: dir.ino),
                directoryAttributes: toAttributes(dirAttr, parentIno: dir.parentIno),
                freeSpace: .noUpdate
            )
        }
    }

    func readSymbolicLink(_ item: FSItem, context: FSContext,
                          replyHandler reply: @escaping @Sendable (FSReadSymlinkResult?, (any Error)?) -> Void) {
        respond(reply) {
            let it = try castItem(item)
            return try withHandle { h in
                var buf = [CChar](repeating: 0, count: Int(PATH_MAX)); var outLen = 0
                var rc = layr_vfs_readlink(h, it.ino, &buf, buf.count, &outLen)
                if rc == -ERANGE && outLen > buf.count {
                    buf = [CChar](repeating: 0, count: outLen)
                    rc = layr_vfs_readlink(h, it.ino, &buf, buf.count, &outLen)
                }
                try checkRC(rc)
                let data = buf.prefix(outLen).withUnsafeBytes { Data($0) }
                return FSReadSymlinkResult(contents: FSFileName(data: data), symlinkAttributes: toAttributes(try fetchAttr(h, ino: it.ino), parentIno: it.parentIno))
            }
        }
    }

    func enumerateDirectory(_ directory: FSItem, startingAt cookie: FSDirectoryCookie, verifier: FSDirectoryVerifier,
                            attributes attrReq: FSItem.GetAttributesRequest?, packer: FSDirectoryEntryPacker,
                            context: FSContext, replyHandler reply: @escaping @Sendable (FSEnumerateDirectoryResult?, (any Error)?) -> Void) {
        // Cookies are stateless positions (layr-vfs-core `readdir`): any cookie resumes, so the
        // verifier is not checked. FSKit turns `.invalidDirectoryCookie` into a silent end of
        // directory, so this path must never depend on cursor state.
        respond(reply) {
            let dir = try castItem(directory); let withAttrs = attrReq != nil
            var rustCookie: UInt64 = cookie.rawValue
            if !withAttrs {
                if rustCookie == 0 {
                    if !packer.packEntry(name: FSFileName(string: "."), itemType: .directory, itemID: fsID(dir.ino), nextCookie: FSDirectoryCookie(1), attributes: nil) {
                        return FSEnumerateDirectoryResult(verifier: 1)
                    }
                    rustCookie = 1
                }
                if rustCookie == 1 {
                    if !packer.packEntry(name: FSFileName(string: ".."), itemType: .directory, itemID: fsID(dir.parentIno), nextCookie: FSDirectoryCookie(2), attributes: nil) {
                        return FSEnumerateDirectoryResult(verifier: 1)
                    }
                    rustCookie = 2
                }
                if rustCookie == 2 { rustCookie = 0 }
            }
            return try withHandle { h in
                try withUnsafeTemporaryAllocation(of: LayrVfsDirEntry.self, capacity: 64) { entries in
                    try withUnsafeTemporaryAllocation(of: LayrVfsAttr.self, capacity: withAttrs ? 64 : 0) { attrBuf in
                        let attrPtr = withAttrs ? attrBuf.baseAddress : nil
                        while true {
                            var outCount = 0; var outEof: UInt8 = 0
                            let rc = layr_vfs_readdir_v3(h, dir.ino, rustCookie, entries.baseAddress, attrPtr, entries.count, &outCount, &outEof)
                            if rc == -EINVAL { throw FSError(.invalidDirectoryCookie) }
                            try checkRC(rc)
                            var packedAll = true
                            for idx in 0..<outCount {
                                var e = entries[idx]
                                let nameData = withUnsafeBytes(of: &e.name) { Data($0.prefix(Int(e.name_len))) }
                                let attrs = (withAttrs && attrBuf[idx].ino != 0) ? toAttributes(attrBuf[idx], parentIno: dir.ino) : nil
                                if !packer.packEntry(name: FSFileName(data: nameData), itemType: itemType(e.file_type), itemID: fsID(e.ino),
                                                     nextCookie: FSDirectoryCookie(e.cookie), attributes: attrs) {
                                    packedAll = false; break
                                }
                                rustCookie = e.cookie
                            }
                            if !packedAll || outEof != 0 || outCount == 0 { break }
                        }
                        return FSEnumerateDirectoryResult(verifier: 1)
                    }
                }
            }
        }
    }

    // MARK: - XattrHandler

    func getXattr(named name: FSFileName, of item: FSItem, context: FSContext,
                  replyHandler reply: @escaping @Sendable (FSGetXattrResult?, (any Error)?) -> Void) {
        respond(reply) {
            let it = try castItem(item)
            let value = try withHandle { h in
                try sizedRead { buf, len, need in try withXattrNameBytes(name) { p, l in layr_vfs_getxattr(h, it.ino, p, l, buf, len, &need) } }
            }
            guard let r = FSGetXattrResult(xattrValue: Data(value)) else { throw fs_errorForPOSIXError(EIO) }
            return r
        }
    }

    func setXattr(named name: FSFileName, to value: Data?, on item: FSItem, policy: FSVolume.SetXattrPolicy,
                  context: FSContext, replyHandler reply: @escaping @Sendable (FSSetXattrResult?, (any Error)?) -> Void) {
        respond(reply) {
            try requireWritable(); let it = try castItem(item)
            let code: UInt32
            switch policy {
            case .alwaysSet: code = LAYR_VFS_XATTR_SET
            case .mustCreate: code = LAYR_VFS_XATTR_CREATE
            case .mustReplace: code = LAYR_VFS_XATTR_REPLACE
            case .delete: code = LAYR_VFS_XATTR_DELETE
            @unknown default: throw fs_errorForPOSIXError(EINVAL)
            }
            if code != LAYR_VFS_XATTR_DELETE && value == nil { throw fs_errorForPOSIXError(EINVAL) }
            try withHandle { h in
                try withXattrNameBytes(name) { p, l in
                    if let val = value {
                        try val.withUnsafeBytes { raw in
                            try checkRC(layr_vfs_setxattr(h, it.ino, p, l, raw.baseAddress?.assumingMemoryBound(to: UInt8.self), raw.count, code))
                        }
                    } else {
                        try checkRC(layr_vfs_setxattr(h, it.ino, p, l, nil, 0, code))
                    }
                }
            }
            guard let r = FSSetXattrResult(freeSpace: .noUpdate) else { throw fs_errorForPOSIXError(EIO) }
            return r
        }
    }

    func listXattrs(of item: FSItem, context: FSContext,
                    replyHandler reply: @escaping @Sendable (FSListXattrsResult?, (any Error)?) -> Void) {
        respond(reply) {
            let it = try castItem(item)
            let list = try withHandle { h in
                try sizedRead { buf, len, need in layr_vfs_listxattr(h, it.ino, buf, len, &need) }
            }
            let names = list.split(separator: 0, omittingEmptySubsequences: true).map { FSFileName(data: Data($0)) }
            guard let r = FSListXattrsResult(xattrNames: names) else { throw fs_errorForPOSIXError(EIO) }
            return r
        }
    }

    private func sizedRead(_ fill: (UnsafeMutablePointer<UInt8>?, Int, inout Int) throws -> Int32) throws -> [UInt8] {
        var need = 0
        var buf: [UInt8] = []
        for _ in 0..<8 {
            let rc = try buf.withUnsafeMutableBufferPointer { try fill($0.baseAddress, $0.count, &need) }
            if rc == 0 && need <= buf.count { return Array(buf.prefix(need)) }
            if rc != 0 && rc != -ERANGE { try checkRC(rc) }
            buf = [UInt8](repeating: 0, count: need)
        }
        throw fs_errorForPOSIXError(ERANGE)
    }

    // MARK: - ReadWriteHandler

    func read(from item: FSItem, at offset: off_t, length: Int, into buffer: FSMutableFileDataBuffer,
              replyHandler reply: @escaping @Sendable (FSReadFileResult?, (any Error)?) -> Void) {
        respond(reply) {
            guard offset >= 0, length >= 0 else { throw fs_errorForPOSIXError(EINVAL) }
            let it = try castItem(item)
            var bytesRead = 0; var attr = LayrVfsAttr()
            try withHandle { h in
                try buffer.withUnsafeMutableBytes { raw in
                    try checkRC(layr_vfs_read_v2(h, it.ino, UInt64(offset), raw.baseAddress?.assumingMemoryBound(to: UInt8.self), min(length, raw.count), &bytesRead, &attr))
                }
            }
            return FSReadFileResult(bytesRead: bytesRead, itemAttributes: toAttributes(attr, parentIno: it.parentIno))
        }
    }

    func write(contents: Data, to item: FSItem, at offset: off_t,
               replyHandler reply: @escaping @Sendable (FSWriteFileResult?, (any Error)?) -> Void) {
        respond(reply) {
            try requireWritable(); guard offset >= 0 else { throw fs_errorForPOSIXError(EINVAL) }
            let it = try castItem(item)
            var written = 0; var attr = LayrVfsAttr()
            try withHandle { h in
                try contents.withUnsafeBytes { raw in
                    try checkRC(layr_vfs_write_v2(h, it.ino, UInt64(offset), raw.baseAddress?.assumingMemoryBound(to: UInt8.self), raw.count, &written, &attr))
                }
            }
            return FSWriteFileResult(bytesWritten: written, itemAttributes: toAttributes(attr, parentIno: it.parentIno), freeSpace: .noUpdate)
        }
    }
}
