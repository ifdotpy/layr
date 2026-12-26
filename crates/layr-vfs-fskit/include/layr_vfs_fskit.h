#ifndef LAYR_VFS_FSKIT_H
#define LAYR_VFS_FSKIT_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* File type constants matching LayrVfsAttr.file_type and LayrVfsDirEntry.file_type. */
#define LAYR_VFS_TYPE_REGULAR   1u
#define LAYR_VFS_TYPE_DIRECTORY 2u
#define LAYR_VFS_TYPE_SYMLINK   3u

/* Synthetic project-root inode numbers (mount_id == 0). */
#define LAYR_VFS_PROJECT_ROOT_INO 1ull
#define LAYR_VFS_LINES_DIR_INO    2ull
#define LAYR_VFS_RUNS_DIR_INO     3ull

/* Smallest cookie of a directory entry; 1 to 15 are free for adapter entries (`.` = 1, `..` = 2). */
#define LAYR_VFS_FIRST_ENTRY_COOKIE 16ull

/*
 * C ABI version. Bumped on every incompatible change (3: zero-copy read_v2/write_v2,
 * batch readdir_v3, bundled parent-dir attrs on create/mkdir/symlink/unlink/rmdir).
 * Check layr_vfs_abi_version() == LAYR_VFS_ABI_VERSION before use.
 */
#define LAYR_VFS_ABI_VERSION 3u
uint32_t layr_vfs_abi_version(void);

/* Maximum UTF-8 filename buffer size in LayrVfsDirEntry (255 bytes + NUL). */
#define LAYR_VFS_MAX_NAME_LEN 256u

/* Bitmask flags for LayrVfsSetAttr.valid_mask. */
#define LAYR_VFS_SETATTR_MODE  (1u << 0)
#define LAYR_VFS_SETATTR_SIZE  (1u << 1)
#define LAYR_VFS_SETATTR_MTIME (1u << 2)
#define LAYR_VFS_SETATTR_ATIME (1u << 3)

/* Policies for layr_vfs_setxattr (the values of FSKit's FSSetXattrPolicy). */
#define LAYR_VFS_XATTR_SET     0u
#define LAYR_VFS_XATTR_CREATE  1u
#define LAYR_VFS_XATTR_REPLACE 2u
#define LAYR_VFS_XATTR_DELETE  3u
/* Largest extended attribute value (layr-vfs-core XATTR_MAX_VALUE_LEN). */
#define LAYR_VFS_XATTR_MAX_VALUE_LEN 65536u

/* Optional flags for layr_vfs_rename. */
#define LAYR_VFS_RENAME_NOREPLACE (1u << 0)

/* Opaque handle owning a ProjectVfs, ObjectPool, and shared TreeCache. */
typedef struct LayrProjectVfsHandle LayrProjectVfsHandle;

/* File attributes returned by lookup, getattr, setattr, create, mkdir, symlink. */
typedef struct LayrVfsAttr {
    uint64_t ino;
    uint64_t generation;
    uint64_t size;
    uint64_t blocks;
    int64_t  mtime_sec;
    uint32_t mtime_nsec;
    uint32_t file_type;   /* LAYR_VFS_TYPE_* */
    uint32_t mode;        /* POSIX permission bits (07777) */
    uint32_t posix_mode;  /* Full st_mode (S_IF* | perm) */
    uint32_t nlink;
    uint32_t uid;
    uint32_t gid;
    uint32_t ctime_nsec;
    int64_t  ctime_sec;
    int64_t  atime_sec;
} LayrVfsAttr;

/* Single directory entry returned by layr_vfs_readdir_v2. */
typedef struct LayrVfsDirEntry {
    uint64_t ino;
    uint64_t cookie;      /* Next cursor position immediately after this entry */
    uint32_t file_type;   /* LAYR_VFS_TYPE_* */
    uint32_t name_len;    /* UTF-8 byte length excluding NUL terminator */
    char     name[LAYR_VFS_MAX_NAME_LEN];
} LayrVfsDirEntry;

/* Filesystem capacity statistics returned by layr_vfs_statfs. */
typedef struct LayrVfsStatFs {
    uint64_t blocks;
    uint64_t bfree;
    uint64_t bavail;
    uint64_t files;
    uint64_t ffree;
    uint32_t bsize;
    uint32_t namelen;
    uint32_t frsize;
    uint32_t _pad;
} LayrVfsStatFs;

/* Attribute update request for layr_vfs_setattr. */
typedef struct LayrVfsSetAttr {
    uint32_t valid_mask;  /* Bitmask of LAYR_VFS_SETATTR_* */
    uint32_t mode;
    uint64_t size;
    int64_t  mtime_sec;
    uint32_t mtime_nsec;
    uint32_t _pad;
    int64_t  atime_sec;
} LayrVfsSetAttr;

/*
 * Project lifecycle.
 *
 * `layr_vfs_project_open` returns NULL on error. All other functions returning `int`
 * return 0 on success or a negative POSIX `-errno` on error and never unwind across FFI.
 */
LayrProjectVfsHandle *layr_vfs_project_open(
    const char *objects_root,
    const char *project_dir,
    int64_t baseline_mtime);

void layr_vfs_project_close(LayrProjectVfsHandle *handle);

/*
 * Local Unix-socket HTTP/1.1 control server (`<project_dir>/layrfs2.sock`).
 *
 * If `sock_path` is NULL or empty, binds `<project_dir>/layrfs2.sock`.
 * `layr_vfs_project_stop_control` stops the server and unlinks the socket file;
 * `layr_vfs_project_close` also stops and cleans up any active control server.
 */
int layr_vfs_project_start_control(
    LayrProjectVfsHandle *handle,
    const char *sock_path);

int layr_vfs_project_stop_control(
    LayrProjectVfsHandle *handle);

/*
 * Line and run attachment (sub-ms, single FSKit volume exposing /lines/<name> and /runs/<id>).
 *
 * `layers_json` may be NULL, empty, or a JSON array of layer descriptors ordered lowest
 * to highest priority:
 *   - {"kind":"git","name":"main","root_tree":"<40-hex-oid>","default_mtime":1700000000}
 *   - {"kind":"layr","name":"base","root_tree":"<64-hex-oid>"}
 *   - {"kind":"encrypted","name":"private","root_tree":"<64-hex-oid>","key_base64":"<b64>"}
 * A restricted line supplies {"layers":[...],"write_policy":{...}} instead.
 */
int layr_vfs_add_line(
    LayrProjectVfsHandle *handle,
    const char *name,
    const char *line_dir,
    const char *layers_json,
    int64_t baseline_mtime);

int layr_vfs_remove_line(
    LayrProjectVfsHandle *handle,
    const char *name);

int layr_vfs_fork_line(
    LayrProjectVfsHandle *handle,
    const char *src_name,
    const char *dst_name,
    const char *dst_dir);

int layr_vfs_add_run(
    LayrProjectVfsHandle *handle,
    const char *run_id,
    const char *run_dir,
    const char *layers_json,
    int64_t baseline_mtime);

int layr_vfs_remove_run(
    LayrProjectVfsHandle *handle,
    const char *run_id);

/* Core VFS operations routed across the single ProjectVfs volume. */
int layr_vfs_lookup(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len,
    LayrVfsAttr *out_attr);

int layr_vfs_getattr(
    LayrProjectVfsHandle *handle,
    uint64_t ino,
    LayrVfsAttr *out_attr);

int layr_vfs_setattr(
    LayrProjectVfsHandle *handle,
    uint64_t ino,
    const LayrVfsSetAttr *set_attr,
    LayrVfsAttr *out_attr);

/*
 * Paginated directory enumeration with stateless cookies.
 *
 * Pass cookie = 0 to start, then the cookie of the last entry you used. Any cookie that a
 * previous call returned resumes from the current listing: no cursor state, no verifier.
 * Entry cookies are >= LAYR_VFS_FIRST_ENTRY_COOKIE, so smaller values are free for `.` and `..`.
 * Returns -EINVAL for a cookie this library never produced.
 */
int layr_vfs_readdir_v2(
    LayrProjectVfsHandle *handle,
    uint64_t dir_ino,
    uint64_t cookie,
    LayrVfsDirEntry *out_entries,
    size_t max_entries,
    size_t *out_count,
    uint8_t *out_eof);

/* Like layr_vfs_readdir_v2, also populating out_attrs[0..*out_count] when out_attrs != NULL. */
int layr_vfs_readdir_v3(
    LayrProjectVfsHandle *handle,
    uint64_t dir_ino,
    uint64_t cookie,
    LayrVfsDirEntry *out_entries,
    LayrVfsAttr *out_attrs,
    size_t max_entries,
    size_t *out_count,
    uint8_t *out_eof);

/*
 * Extended attributes. They are metadata kept in memory for the life of the mount: not
 * committed, not journaled, and they do not mark a file dirty. get/list return -ERANGE with
 * *out_len set when buf is too small (pass buf_len = 0 to ask for the size); a missing
 * attribute is -ENOATTR. list returns the names, each followed by a NUL byte.
 */
int layr_vfs_getxattr(LayrProjectVfsHandle *handle, uint64_t ino, const char *name, size_t name_len,
                      uint8_t *buf, size_t buf_len, size_t *out_len);
int layr_vfs_listxattr(LayrProjectVfsHandle *handle, uint64_t ino, uint8_t *buf, size_t buf_len, size_t *out_len);
int layr_vfs_setxattr(LayrProjectVfsHandle *handle, uint64_t ino, const char *name, size_t name_len,
                      const uint8_t *value, size_t value_len, uint32_t policy);

int layr_vfs_read(
    LayrProjectVfsHandle *handle,
    uint64_t ino,
    uint64_t offset,
    uint8_t *buf,
    size_t len,
    size_t *out_read);

/* Zero-copy read directly into buf, also filling out_attr (if non-NULL) in the same call. */
int layr_vfs_read_v2(
    LayrProjectVfsHandle *handle,
    uint64_t ino,
    uint64_t offset,
    uint8_t *buf,
    size_t len,
    size_t *out_read,
    LayrVfsAttr *out_attr);

int layr_vfs_write(
    LayrProjectVfsHandle *handle,
    uint64_t ino,
    uint64_t offset,
    const uint8_t *buf,
    size_t len,
    size_t *out_written);

/* Write data and fill out_attr (if non-NULL) in the same call. */
int layr_vfs_write_v2(
    LayrProjectVfsHandle *handle,
    uint64_t ino,
    uint64_t offset,
    const uint8_t *buf,
    size_t len,
    size_t *out_written,
    LayrVfsAttr *out_attr);

int layr_vfs_create(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len,
    uint32_t mode,
    LayrVfsAttr *out_attr);

int layr_vfs_create_v2(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len,
    uint32_t mode,
    LayrVfsAttr *out_attr,
    LayrVfsAttr *out_dir_attr);

int layr_vfs_mkdir(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len,
    uint32_t mode,
    LayrVfsAttr *out_attr);

int layr_vfs_mkdir_v2(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len,
    uint32_t mode,
    LayrVfsAttr *out_attr,
    LayrVfsAttr *out_dir_attr);

int layr_vfs_unlink(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len);

int layr_vfs_unlink_v2(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len,
    LayrVfsAttr *out_removed_attr,
    LayrVfsAttr *out_dir_attr);

int layr_vfs_rmdir(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len);

int layr_vfs_rmdir_v2(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len,
    LayrVfsAttr *out_removed_attr,
    LayrVfsAttr *out_dir_attr);

int layr_vfs_rename(
    LayrProjectVfsHandle *handle,
    uint64_t old_parent,
    const char *old_name,
    size_t old_len,
    uint64_t new_parent,
    const char *new_name,
    size_t new_len,
    uint32_t flags);

int layr_vfs_symlink(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len,
    const char *target,
    size_t target_len,
    LayrVfsAttr *out_attr);

int layr_vfs_symlink_v2(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len,
    const char *target,
    size_t target_len,
    LayrVfsAttr *out_attr,
    LayrVfsAttr *out_dir_attr);

int layr_vfs_readlink(
    LayrProjectVfsHandle *handle,
    uint64_t ino,
    char *buf,
    size_t buf_len,
    size_t *out_len);

/*
 * Writable opens. FSKit reports open modes per item: call with open = 1 when an item gains
 * write access and open = 0 when it loses it (calls that do not change the state do nothing,
 * so a close may always pass 0 when write access is gone). While an item is open for writing
 * its path is in every change answer, so a write through a shared mapping that the kernel has
 * not flushed yet is never missed by status, snap or Git. Opening obeys the line's write
 * policy: -EROFS on a read-only path, -EISDIR on a directory.
 */
int layr_vfs_set_open_for_write(LayrProjectVfsHandle *handle, uint64_t ino, uint8_t open);

int layr_vfs_reclaim(
    LayrProjectVfsHandle *handle,
    uint64_t ino,
    uint64_t nlookup);

int layr_vfs_statfs(
    LayrProjectVfsHandle *handle,
    LayrVfsStatFs *out_statfs);

/* Managed symlinks (e.g. .git, target/, out/) and 1-ms upper-layer epochs. */
int layr_vfs_set_managed_link(
    LayrProjectVfsHandle *handle,
    const char *line_name,
    const char *rel_path,
    const char *target);

int layr_vfs_checkpoint(
    LayrProjectVfsHandle *handle,
    const char *line_name,
    const char *label,
    uint64_t *out_epoch);

int layr_vfs_rollback(
    LayrProjectVfsHandle *handle,
    const char *line_name,
    uint64_t epoch);

#ifdef __cplusplus
}
#endif

#endif /* LAYR_VFS_FSKIT_H */
