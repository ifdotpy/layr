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

/* Maximum UTF-8 filename buffer size in LayrVfsDirEntry (255 bytes + NUL). */
#define LAYR_VFS_MAX_NAME_LEN 256u

/* Bitmask flags for LayrVfsSetAttr.valid_mask. */
#define LAYR_VFS_SETATTR_MODE  (1u << 0)
#define LAYR_VFS_SETATTR_SIZE  (1u << 1)
#define LAYR_VFS_SETATTR_MTIME (1u << 2)
#define LAYR_VFS_SETATTR_ATIME (1u << 3)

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

/* Single directory entry returned by layr_vfs_readdir. */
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
 * Stable paginated directory enumeration.
 *
 * Pass cookie = 0, verifier = 0 to start a new enumeration snapshot. On continuation
 * calls pass the previous entry's cookie and the returned `out_verifier`.
 * Returns -ESTALE if the verifier is stale/evicted and -EINVAL if the cookie is invalid.
 */
int layr_vfs_readdir(
    LayrProjectVfsHandle *handle,
    uint64_t dir_ino,
    uint64_t cookie,
    uint64_t verifier,
    uint64_t *out_verifier,
    LayrVfsDirEntry *out_entries,
    size_t max_entries,
    size_t *out_count,
    uint8_t *out_eof);

int layr_vfs_read(
    LayrProjectVfsHandle *handle,
    uint64_t ino,
    uint64_t offset,
    uint8_t *buf,
    size_t len,
    size_t *out_read);

int layr_vfs_write(
    LayrProjectVfsHandle *handle,
    uint64_t ino,
    uint64_t offset,
    const uint8_t *buf,
    size_t len,
    size_t *out_written);

int layr_vfs_create(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len,
    uint32_t mode,
    LayrVfsAttr *out_attr);

int layr_vfs_mkdir(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len,
    uint32_t mode,
    LayrVfsAttr *out_attr);

int layr_vfs_unlink(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len);

int layr_vfs_rmdir(
    LayrProjectVfsHandle *handle,
    uint64_t parent_ino,
    const char *name,
    size_t name_len);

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

int layr_vfs_readlink(
    LayrProjectVfsHandle *handle,
    uint64_t ino,
    char *buf,
    size_t buf_len,
    size_t *out_len);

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
