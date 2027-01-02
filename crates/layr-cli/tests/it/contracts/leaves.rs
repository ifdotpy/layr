// Closed compile-time inventory of every executable CLI leaf in `layr` (plus `layr-cc`).
// Included by both `tests/it/contracts/mod.rs` and `layr-cli/src/main.rs::surface_tests`.

macro_rules! define_leaves {
    ($($variant:ident => $path:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[repr(u16)]
        pub enum Leaf {
            $($variant,)+
        }

        impl Leaf {
            pub const ALL: &'static [Leaf] = &[$(Leaf::$variant,)+];
            #[allow(dead_code)]
            pub const COUNT: usize = Self::ALL.len();

            pub const fn path(self) -> &'static str {
                match self {
                    $(Leaf::$variant => $path,)+
                }
            }

            #[allow(dead_code)]
            pub const fn hash(self) -> u64 {
                layr_objects::cost::leaf_hash(self.path())
            }
        }
    };
}

define_leaves! {
    New => "new",
    Fork => "fork",
    Close => "close",
    Snap => "snap",
    Status => "status",
    Diff => "diff",
    Log => "log",
    Undo => "undo",
    Run => "run",
    LayerList => "layer list",
    LayerCreate => "layer create",
    LayerGrant => "layer grant",
    LayerRotate => "layer rotate",
    ReviewSelf => "review",
    ReviewOpen => "review open",
    ReviewList => "review list",
    ReviewShow => "review show",
    ReviewClose => "review close",
    ReviewApprove => "review approve",
    ReviewRequestChanges => "review request-changes",
    ReviewComment => "review comment",
    ReviewAttach => "review attach",
    Land => "land",
    Release => "release",
    Pull => "pull",
    Push => "push",
    TrustId => "trust id",
    TrustInvite => "trust invite",
    TrustPair => "trust pair",
    TrustJoin => "trust join",
    TrustPeers => "trust peers",
    TrustGrant => "trust grant",
    TrustRevoke => "trust revoke",
    TrustGate => "trust gate",
    TrustRemoteAdd => "trust remote add",
    TrustRemoteList => "trust remote list",
    TrustRemoteRemove => "trust remote remove",
    DaemonStart => "daemon start",
    DaemonRestart => "daemon restart",
    DaemonStop => "daemon stop",
    DaemonStatus => "daemon status",
    SysGc => "sys gc",
    SysSweep => "sys sweep",
    SysArchive => "sys archive",
    SysRestore => "sys restore",
    SysStats => "sys stats",
    SysDoctor => "sys doctor",
    SysConfigGet => "sys config get",
    SysConfigSet => "sys config set",
    SysConfigList => "sys config list",
    SysUpdate => "sys update",
    SysVersion => "sys version",
    SysWatch => "sys watch",
    GitFsmonitor => "git fsmonitor",
    GitRevParse => "git rev-parse",
    GitShow => "git show",
    GitBlame => "git blame",
    GitRefSet => "git ref set",
    GitRefList => "git ref list",
    GitRefDelete => "git ref delete",
    GitRefNative => "git ref native",
    GitRefImport => "git ref import",
    GitTag => "git tag",
    GitStashPush => "git stash push",
    GitStashPop => "git stash pop",
    GitStashList => "git stash list",
    GitRebase => "git rebase",
    GitCherryPick => "git cherry-pick",
    GitRevert => "git revert",
    CacheMount => "cache mount",
    CachePublish => "cache publish",
    CacheUnmount => "cache unmount",
    CacheStatus => "cache status",
    CacheSave => "cache save",
    CacheSaveExt4 => "cache save-ext4",
    CacheWarm => "cache warm",
    CacheFetchWarm => "cache fetch-warm",
    CacheStats => "cache stats",
    CacheSweep => "cache sweep",
    CacheClean => "cache clean",
    CacheGc => "cache gc",
    CacheCc => "cache cc",
    CacheSeedCc => "cache seed-cc",
    McpServe => "mcp serve",
    Why => "why",
    Merge => "merge",
    LineFork => "line fork",
    CheckpointRollback => "checkpoint rollback",
    Bisect => "bisect",
    QueueAdd => "queue add",
    PeerStatus => "peer status",
    PeerGc => "peer gc",
    PeerPrune => "peer prune",
    NodeFreeze => "node freeze",
    ImageCompose => "image compose",
    SnapshotterServe => "snapshotter serve",
    MemoRun => "memo run",
    DebugFreeze => "debug freeze",
    DebugRestore => "debug restore",
    Clone => "clone",
    LayrCc => "layr-cc",
}
