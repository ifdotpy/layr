// LayrFS2Shim.swift — Thin macOS 27 FSKit adapter over Rust `layr-vfs-fskit` C ABI.
//
// Single FSKit volume per project exposing `/lines/*` and `/runs/*` via `ProjectVfs`:
// - Zero global Stats locks, zero MemIndex tables, zero keepRemoved FD leaks.
// - All VFS semantics, CoW epochs, TreeCache, FdCache, and nlookup refcounting live in Rust.
// - Safe UInt64 directory cookies (no signed Int overflow) and proper FSError on stale verifiers.

import CryptoKit
import Darwin
import Foundation
import FSKit
import OSLog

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

final class LayrFS2Item: FSItem, @unchecked Sendable {
    let ino: UInt64
    let fileType: FSItem.ItemType
    var parentIno: UInt64
    var lookupRefs: UInt64

    init(ino: UInt64, parentIno: UInt64, fileType: FSItem.ItemType, lookupRefs: UInt64) {
        self.ino = ino; self.parentIno = parentIno; self.fileType = fileType; self.lookupRefs = lookupRefs
        super.init()
    }
}

final class LayrFS2FileSystem: FSUnaryFileSystem, FSUnaryFileSystemOperations, @unchecked Sendable {
    private var volumes: [String: LayrFS2Volume] = [:]
    private let volumesLock = NSLock()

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
        let name = r.url.lastPathComponent.isEmpty ? "layrfs2" : r.url.lastPathComponent
        reply(.usable(name: name, containerID: FSContainerIdentifier(uuid: Self.stableUUID(for: r.url.path))), nil)
    }

    func loadResource(resource: FSResource, options: FSTaskOptions,
                      replyHandler reply: @escaping @Sendable (FSVolume?, (any Error)?) -> Void) {
        guard let r = resource as? FSPathURLResource else { reply(nil, fs_errorForPOSIXError(EINVAL)); return }
        let readOnly = !r.isWritable || options.taskOptions.contains("--rdonly") || options.taskOptions.contains("-r")
        do {
            let vol = try LayrFS2Volume(resource: r, readOnly: readOnly, volumeID: Self.stableUUID(for: r.url.path))
            volumesLock.lock(); volumes[r.url.path] = vol; volumesLock.unlock()
            containerStatus = .ready
            reply(vol, nil)
        } catch {
            reply(nil, error)
        }
    }

    func unloadResource(resource: FSResource, options: FSTaskOptions,
                        replyHandler reply: @escaping @Sendable ((any Error)?) -> Void) {
        if let r = resource as? FSPathURLResource {
            volumesLock.lock(); let vol = volumes.removeValue(forKey: r.url.path); volumesLock.unlock()
            vol?.closeHandle()
        }
        reply(nil)
    }

    func didFinishLoading() {}
}

final class LayrFS2Volume: FSVolume, FSVolume.Handler, FSVolume.PathConfOperations,
    FSVolume.ReadWriteHandler, @unchecked Sendable
{
    private let resource: FSPathURLResource
    private let readOnly: Bool
    private let handleLock = NSLock()
    private var handle: OpaquePointer?
    private let tableLock = NSLock()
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
        guard let h = layr_vfs_project_open(objectsRoot, resource.url.path, baseline) else {
            layrfs2Log.error("layr_vfs_project_open failed objectsRoot=\(objectsRoot, privacy: .public) project=\(resource.url.path, privacy: .public)")
            throw fs_errorForPOSIXError(EIO)
        }
        for line in cfg?.lines ?? [] {
            let rc = layr_vfs_add_line(h, line.name, line.dir, line.layersJSON ?? "[]", line.baselineMtime ?? baseline)
            if rc < 0 {
                layrfs2Log.error("layr_vfs_add_line failed line=\(line.name, privacy: .public) rc=\(rc)")
                layr_vfs_project_close(h); throw fs_errorForPOSIXError(-rc)
            }
            for (rel, target) in line.managedLinks ?? [:] {
                let lrc = layr_vfs_set_managed_link(h, line.name, rel, target)
                if lrc < 0 {
                    layrfs2Log.error("layr_vfs_set_managed_link failed line=\(line.name, privacy: .public) rel=\(rel, privacy: .public) rc=\(lrc)")
                    layr_vfs_project_close(h); throw fs_errorForPOSIXError(-lrc)
                }
            }
        }
        for run in cfg?.runs ?? [] {
            let rc = layr_vfs_add_run(h, run.name, run.dir, run.layersJSON ?? "[]", run.baselineMtime ?? baseline)
            if rc < 0 {
                layrfs2Log.error("layr_vfs_add_run failed run=\(run.name, privacy: .public) rc=\(rc)")
                layr_vfs_project_close(h); throw fs_errorForPOSIXError(-rc)
            }
        }
        let sockPath = resource.url.appendingPathComponent("layrfs2.sock").path
        let ctrlRC = layr_vfs_project_start_control(h, sockPath)
        if ctrlRC < 0 {
            layrfs2Log.error("layr_vfs_project_start_control failed sock=\(sockPath, privacy: .public) rc=\(ctrlRC)")
            layr_vfs_project_close(h); throw fs_errorForPOSIXError(-ctrlRC)
        }

        self.handle = h
        self.rootItem = LayrFS2Item(ino: LAYR_VFS_PROJECT_ROOT_INO, parentIno: LAYR_VFS_PROJECT_ROOT_INO, fileType: .directory, lookupRefs: 0)
        self.items[LAYR_VFS_PROJECT_ROOT_INO] = self.rootItem
        let name = resource.url.lastPathComponent.isEmpty ? "layrfs2" : resource.url.lastPathComponent
        super.init(volumeID: FSVolume.Identifier(uuid: volumeID), volumeName: FSFileName(string: name))
    }

    deinit { closeHandle() }

    func closeHandle() {
        handleLock.lock(); let h = handle; handle = nil; handleLock.unlock()
        if let h {
            _ = layr_vfs_project_stop_control(h)
            layr_vfs_project_close(h)
        }
        tableLock.lock(); items.removeAll(); tableLock.unlock()
    }

    // MARK: - Helpers

    private func respond<R>(_ reply: @escaping @Sendable (R?, (any Error)?) -> Void, _ body: () throws -> R?) {
        do {
            guard let res = try body() else { throw fs_errorForPOSIXError(EIO) }
            reply(res, nil)
        } catch {
            reply(nil, error)
        }
    }

    private func requireHandle() throws -> OpaquePointer {
        handleLock.lock(); defer { handleLock.unlock() }
        guard let h = handle else { throw fs_errorForPOSIXError(ESTALE) }
        return h
    }

    private func requireWritable() throws { if readOnly { throw fs_errorForPOSIXError(EROFS) } }
    private func castItem(_ item: FSItem) throws -> LayrFS2Item {
        guard let it = item as? LayrFS2Item else { throw fs_errorForPOSIXError(EINVAL) }
        return it
    }
    private func validateName(_ name: FSFileName) throws -> String {
        guard let s = name.string, !s.isEmpty, !s.contains("/") else { throw fs_errorForPOSIXError(EILSEQ) }
        return s
    }
    private func checkRC(_ rc: Int32) throws { if rc < 0 { throw fs_errorForPOSIXError(-rc) } }
    private func fsID(_ ino: UInt64) -> FSItem.Identifier {
        ino == LAYR_VFS_PROJECT_ROOT_INO ? .rootDirectory : (FSItem.Identifier(rawValue: ino) ?? .invalid)
    }
    private func itemType(_ t: UInt32) -> FSItem.ItemType {
        switch t {
        case LAYR_VFS_TYPE_REGULAR: return .file
        case LAYR_VFS_TYPE_DIRECTORY: return .directory
        case LAYR_VFS_TYPE_SYMLINK: return .symlink
        default: return .unknown
        }
    }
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
    private func internItem(attr: LayrVfsAttr, parentIno: UInt64, addRef: UInt64) -> LayrFS2Item {
        tableLock.lock(); defer { tableLock.unlock() }
        if let existing = items[attr.ino] {
            existing.parentIno = parentIno; existing.lookupRefs &+= addRef; return existing
        }
        let item = LayrFS2Item(ino: attr.ino, parentIno: parentIno, fileType: itemType(attr.file_type), lookupRefs: addRef)
        items[attr.ino] = item
        return item
    }
    private func parentInoOf(_ it: LayrFS2Item) -> UInt64 {
        tableLock.lock(); defer { tableLock.unlock() }; return it.parentIno
    }
    private func withNameBytes<R>(_ s: String, _ body: (UnsafePointer<CChar>?, Int) throws -> R) rethrows -> R {
        let utf8 = Array(s.utf8)
        return try utf8.withUnsafeBytes { raw in try body(raw.bindMemory(to: CChar.self).baseAddress, raw.count) }
    }

    // MARK: - PathConfOperations & Volume Lifecycle

    var maximumLinkCount: Int { 1 }
    var maximumNameLength: Int { 255 }
    var restrictsOwnershipChanges: Bool { true }
    var truncatesLongNames: Bool { false }
    var maximumFileSizeInBits: Int { 64 }
    var enableOpenUnlinkEmulation: Bool { false }

    var supportedVolumeCapabilities: FSVolume.SupportedCapabilities {
        let c = FSVolume.SupportedCapabilities()
        c.supportsPersistentObjectIDs = true; c.supportsSymbolicLinks = true; c.supportsHardLinks = false
        c.supportsSparseFiles = true; c.supportsFastStatFS = true; c.supports2TBFiles = true
        c.supports64BitObjectIDs = true; c.supportsHiddenFiles = true; c.caseFormat = .sensitive
        return c
    }

    var volumeStatistics: FSStatFSResult {
        let r = FSStatFSResult(fileSystemTypeName: "layrfs2")
        if let h = try? requireHandle() {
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
        respond(reply) {
            let h = try requireHandle(); let dir = try castItem(directory); let n = try validateName(name)
            if n == "." || n == ".." {
                let targetIno = (n == ".") ? dir.ino : parentInoOf(dir)
                let attr = try fetchAttr(h, ino: targetIno)
                let found: LayrFS2Item
                if n == "." { found = dir } else {
                    tableLock.lock(); found = items[targetIno] ?? rootItem; tableLock.unlock()
                }
                return FSLookupItemResult(foundItem: found, itemName: name, itemAttributes: toAttributes(attr, parentIno: parentInoOf(found)))
            }
            var attr = LayrVfsAttr()
            try withNameBytes(n) { ptr, len in try checkRC(layr_vfs_lookup(h, dir.ino, ptr, len, &attr)) }
            let found = internItem(attr: attr, parentIno: dir.ino, addRef: 1)
            return FSLookupItemResult(foundItem: found, itemName: name, itemAttributes: toAttributes(attr, parentIno: dir.ino))
        }
    }

    func reclaimItem(_ item: FSItem, replyHandler reply: @escaping @Sendable ((any Error)?) -> Void) {
        guard let it = item as? LayrFS2Item, it.ino != LAYR_VFS_PROJECT_ROOT_INO else { reply(nil); return }
        tableLock.lock()
        let refs = it.lookupRefs; it.lookupRefs = 0
        if items[it.ino] === it { items.removeValue(forKey: it.ino) }
        tableLock.unlock()
        if refs > 0, let h = try? requireHandle() { _ = layr_vfs_reclaim(h, it.ino, refs) }
        reply(nil)
    }

    func getAttributes(_ desiredAttributes: FSItem.GetAttributesRequest, of item: FSItem, context: FSContext,
                       replyHandler reply: @escaping @Sendable (FSGetAttributesResult?, (any Error)?) -> Void) {
        respond(reply) {
            let h = try requireHandle(); let it = try castItem(item)
            return FSGetAttributesResult(attributes: toAttributes(try fetchAttr(h, ino: it.ino), parentIno: parentInoOf(it)))
        }
    }

    func setAttributes(_ newAttributes: FSItem.SetAttributesRequest, on item: FSItem, context: FSContext,
                       replyHandler reply: @escaping @Sendable (FSSetAttributesResult?, (any Error)?) -> Void) {
        respond(reply) {
            try requireWritable(); let h = try requireHandle(); let it = try castItem(item)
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
            try checkRC(layr_vfs_setattr(h, it.ino, &req, &out))
            newAttributes.consumedAttributes = consumed
            return FSSetAttributesResult(attributes: toAttributes(out, parentIno: parentInoOf(it)), freeSpace: .noUpdate)
        }
    }

    func createItem(named name: FSFileName, type: FSItem.ItemType, in directory: FSItem,
                    attributes newAttributes: FSItem.SetAttributesRequest, context: FSContext,
                    replyHandler reply: @escaping @Sendable (FSCreateItemResult?, (any Error)?) -> Void) {
        respond(reply) {
            try requireWritable(); let h = try requireHandle(); let dir = try castItem(directory); let n = try validateName(name)
            let mode: UInt32 = newAttributes.isValid(.mode) ? (newAttributes.mode & 0o7777) : (type == .directory ? 0o755 : 0o644)
            var attr = LayrVfsAttr()
            try withNameBytes(n) { ptr, len in
                switch type {
                case .file: try checkRC(layr_vfs_create(h, dir.ino, ptr, len, mode, &attr))
                case .directory: try checkRC(layr_vfs_mkdir(h, dir.ino, ptr, len, mode, &attr))
                default: throw fs_errorForPOSIXError(ENOTSUP)
                }
            }
            newAttributes.consumedAttributes = newAttributes.isValid(.mode) ? [.mode] : []
            let created = internItem(attr: attr, parentIno: dir.ino, addRef: 1)
            let dirAttr = try fetchAttr(h, ino: dir.ino)
            return FSCreateItemResult(
                newItem: created, newItemName: name,
                newItemAttributes: toAttributes(attr, parentIno: dir.ino),
                directoryAttributes: toAttributes(dirAttr, parentIno: parentInoOf(dir)), freeSpace: .noUpdate
            )
        }
    }

    func createSymbolicLink(named name: FSFileName, in directory: FSItem, attributes newAttributes: FSItem.SetAttributesRequest,
                            linkContents contents: FSFileName, context: FSContext,
                            replyHandler reply: @escaping @Sendable (FSCreateSymlinkResult?, (any Error)?) -> Void) {
        respond(reply) {
            try requireWritable(); let h = try requireHandle(); let dir = try castItem(directory); let n = try validateName(name)
            guard let target = contents.string else { throw fs_errorForPOSIXError(EILSEQ) }
            var attr = LayrVfsAttr()
            try withNameBytes(n) { nPtr, nLen in
                try withNameBytes(target) { tPtr, tLen in try checkRC(layr_vfs_symlink(h, dir.ino, nPtr, nLen, tPtr, tLen, &attr)) }
            }
            let created = internItem(attr: attr, parentIno: dir.ino, addRef: 1)
            let dirAttr = try fetchAttr(h, ino: dir.ino)
            return FSCreateSymlinkResult(
                newItem: created, newItemName: name,
                newItemAttributes: toAttributes(attr, parentIno: dir.ino),
                directoryAttributes: toAttributes(dirAttr, parentIno: parentInoOf(dir)), freeSpace: .noUpdate
            )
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
            try requireWritable(); let h = try requireHandle()
            let it = try castItem(item); let src = try castItem(sourceDirectory); let dst = try castItem(destinationDirectory)
            let overPre = try overItem.map { try castItem($0) }.flatMap { try? fetchAttr(h, ino: $0.ino) }
            let sn = try validateName(sourceName); let dn = try validateName(destinationName)
            try withNameBytes(sn) { sPtr, sLen in
                try withNameBytes(dn) { dPtr, dLen in try checkRC(layr_vfs_rename(h, src.ino, sPtr, sLen, dst.ino, dPtr, dLen, 0)) }
            }
            tableLock.lock(); it.parentIno = dst.ino; tableLock.unlock()
            let movedAttr = try fetchAttr(h, ino: it.ino)
            let srcAttr = try fetchAttr(h, ino: src.ino)
            let dstAttr = src === dst ? srcAttr : try fetchAttr(h, ino: dst.ino)
            var overAttrs: FSItem.Attributes? = nil
            if var op = overPre { op.nlink = 0; overAttrs = toAttributes(op, parentIno: dst.ino) }
            return FSRenameItemResult(
                newName: destinationName, renamedItemAttributes: toAttributes(movedAttr, parentIno: dst.ino),
                sourceDirectoryAttributes: toAttributes(srcAttr, parentIno: parentInoOf(src)),
                destinationDirectoryAttributes: toAttributes(dstAttr, parentIno: parentInoOf(dst)),
                overItemAttributes: overAttrs, freeSpace: .noUpdate
            )
        }
    }

    func removeItem(_ item: FSItem, named name: FSFileName, from directory: FSItem, context: FSContext,
                    replyHandler reply: @escaping @Sendable (FSRemoveItemResult?, (any Error)?) -> Void) {
        respond(reply) {
            try requireWritable(); let h = try requireHandle()
            let it = try castItem(item); let dir = try castItem(directory); let n = try validateName(name)
            var preAttr = try fetchAttr(h, ino: it.ino)
            try withNameBytes(n) { ptr, len in
                try checkRC(it.fileType == .directory ? layr_vfs_rmdir(h, dir.ino, ptr, len) : layr_vfs_unlink(h, dir.ino, ptr, len))
            }
            preAttr.nlink = 0
            return FSRemoveItemResult(
                itemAttributes: toAttributes(preAttr, parentIno: dir.ino),
                directoryAttributes: toAttributes(try fetchAttr(h, ino: dir.ino), parentIno: parentInoOf(dir)),
                freeSpace: .noUpdate
            )
        }
    }

    func readSymbolicLink(_ item: FSItem, context: FSContext,
                          replyHandler reply: @escaping @Sendable (FSReadSymlinkResult?, (any Error)?) -> Void) {
        respond(reply) {
            let h = try requireHandle(); let it = try castItem(item)
            var buf = [CChar](repeating: 0, count: Int(PATH_MAX)); var outLen = 0
            var rc = layr_vfs_readlink(h, it.ino, &buf, buf.count, &outLen)
            if rc == -ERANGE && outLen > buf.count {
                buf = [CChar](repeating: 0, count: outLen)
                rc = layr_vfs_readlink(h, it.ino, &buf, buf.count, &outLen)
            }
            try checkRC(rc)
            let data = buf.prefix(outLen).withUnsafeBytes { Data($0) }
            return FSReadSymlinkResult(contents: FSFileName(data: data), symlinkAttributes: toAttributes(try fetchAttr(h, ino: it.ino), parentIno: parentInoOf(it)))
        }
    }

    func enumerateDirectory(_ directory: FSItem, startingAt cookie: FSDirectoryCookie, verifier: FSDirectoryVerifier,
                            attributes attrReq: FSItem.GetAttributesRequest?, packer: FSDirectoryEntryPacker,
                            context: FSContext, replyHandler reply: @escaping @Sendable (FSEnumerateDirectoryResult?, (any Error)?) -> Void) {
        respond(reply) {
            let h = try requireHandle(); let dir = try castItem(directory); let withAttrs = attrReq != nil
            var rawCookie: UInt64 = cookie.rawValue
            if !withAttrs {
                if rawCookie == 0 {
                    if !packer.packEntry(name: FSFileName(string: "."), itemType: .directory, itemID: fsID(dir.ino), nextCookie: FSDirectoryCookie(1), attributes: nil) {
                        return FSEnumerateDirectoryResult(verifier: 1)
                    }
                    rawCookie = 1
                }
                if rawCookie == 1 {
                    if !packer.packEntry(name: FSFileName(string: ".."), itemType: .directory, itemID: fsID(parentInoOf(dir)), nextCookie: FSDirectoryCookie(2), attributes: nil) {
                        return FSEnumerateDirectoryResult(verifier: 1)
                    }
                    rawCookie = 2
                }
            }
            let cookieOffset: UInt64 = withAttrs ? 0 : 2
            var rustCookie: UInt64 = rawCookie >= cookieOffset ? (rawCookie - cookieOffset) : 0
            var curVerifier: UInt64 = (rustCookie == 0) ? 0 : verifier.rawValue
            var entries = [LayrVfsDirEntry](repeating: LayrVfsDirEntry(), count: 64)

            while true {
                var outVer: UInt64 = 0; var outCount = 0; var outEof: UInt8 = 0
                let rc = layr_vfs_readdir(h, dir.ino, rustCookie, curVerifier, &outVer, &entries, entries.count, &outCount, &outEof)
                // macOS 27 FSKit maps both stale directory verifiers (-ESTALE) and invalid cookies (-EINVAL) to `.invalidDirectoryCookie`.
                if rc == -ESTALE || rc == -EINVAL { throw FSError(.invalidDirectoryCookie) }
                try checkRC(rc)
                curVerifier = outVer
                var packedAll = true
                for idx in 0..<outCount {
                    var e = entries[idx]
                    let (nextCookie, overflow) = e.cookie.addingReportingOverflow(cookieOffset)
                    if overflow { throw FSError(.invalidDirectoryCookie) }
                    let nameData = withUnsafeBytes(of: &e.name) { Data($0.prefix(Int(e.name_len))) }
                    let attrs = withAttrs ? (try? toAttributes(fetchAttr(h, ino: e.ino), parentIno: dir.ino)) : nil
                    if !packer.packEntry(name: FSFileName(data: nameData), itemType: itemType(e.file_type), itemID: fsID(e.ino),
                                         nextCookie: FSDirectoryCookie(nextCookie), attributes: attrs) {
                        packedAll = false; break
                    }
                    rustCookie = e.cookie
                }
                if !packedAll || outEof != 0 || outCount == 0 { break }
            }
            return FSEnumerateDirectoryResult(verifier: curVerifier == 0 ? 1 : curVerifier)
        }
    }

    // MARK: - ReadWriteHandler

    func read(from item: FSItem, at offset: off_t, length: Int, into buffer: FSMutableFileDataBuffer,
              replyHandler reply: @escaping @Sendable (FSReadFileResult?, (any Error)?) -> Void) {
        respond(reply) {
            guard offset >= 0, length >= 0 else { throw fs_errorForPOSIXError(EINVAL) }
            let h = try requireHandle(); let it = try castItem(item); var bytesRead = 0
            try buffer.withUnsafeMutableBytes { raw in
                try checkRC(layr_vfs_read(h, it.ino, UInt64(offset), raw.baseAddress?.assumingMemoryBound(to: UInt8.self), min(length, raw.count), &bytesRead))
            }
            return FSReadFileResult(bytesRead: bytesRead, itemAttributes: toAttributes(try fetchAttr(h, ino: it.ino), parentIno: parentInoOf(it)))
        }
    }

    func write(contents: Data, to item: FSItem, at offset: off_t,
               replyHandler reply: @escaping @Sendable (FSWriteFileResult?, (any Error)?) -> Void) {
        respond(reply) {
            try requireWritable(); guard offset >= 0 else { throw fs_errorForPOSIXError(EINVAL) }
            let h = try requireHandle(); let it = try castItem(item); var written = 0
            try contents.withUnsafeBytes { raw in
                try checkRC(layr_vfs_write(h, it.ino, UInt64(offset), raw.baseAddress?.assumingMemoryBound(to: UInt8.self), raw.count, &written))
            }
            return FSWriteFileResult(bytesWritten: written, itemAttributes: toAttributes(try fetchAttr(h, ino: it.ino), parentIno: parentInoOf(it)), freeSpace: .noUpdate)
        }
    }
}
