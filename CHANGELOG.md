# Changelog

## [2.25.2](https://github.com/ifdotpy/layr/compare/v2.25.1...v2.25.2) (2027-01-02)


### Performance

* **linux:** io_uring direct reply, rustix ublk, volatile overlayfs, Landlock v6, and cache diagnostics ([#626](https://github.com/ifdotpy/layr/issues/626)) ([26db8f9](https://github.com/ifdotpy/layr/commit/26db8f9c054f6fe3e9193236ab88e1ae118952f8))

## [2.25.1](https://github.com/ifdotpy/layr/compare/v2.25.0...v2.25.1) (2027-01-02)


### Bug Fixes

* **vfs:** UDS host auth, F_SETLEASE/tmpfs cache safety, Linux --no-net sandbox, and strict mmap cost contracts ([#624](https://github.com/ifdotpy/layr/issues/624)) ([12441a0](https://github.com/ifdotpy/layr/commit/12441a0bf5e6f78e4bbde71e4c805ec7f0708ffc))

## [2.25.0](https://github.com/ifdotpy/layr/compare/v2.24.5...v2.25.0) (2027-01-01)


### Features

* **cc:** add clang-cl caching, Windows loopback IPC, and native Windows support ([#616](https://github.com/ifdotpy/layr/issues/616)) ([7bac591](https://github.com/ifdotpy/layr/commit/7bac591a8e526288a5a52ebd2ebe0b3d0868db35))


### Performance

* **cache:** add ThinLTO backend caching and cut Clang cold-miss passes ([#617](https://github.com/ifdotpy/layr/issues/617)) ([02144bb](https://github.com/ifdotpy/layr/commit/02144bb974a946d8d035cc8fb1b39934e62e2a33))
* **cache:** enable Clang direct mode on Apple/Chromium, unlimited action cache default, parallel GC, and event-driven reachability GC ([#611](https://github.com/ifdotpy/layr/issues/611)) ([a854e13](https://github.com/ifdotpy/layr/commit/a854e13bcc1b7bb192e4fcfddfe5f2740f6b9794))

## [2.24.5](https://github.com/ifdotpy/layr/compare/v2.24.4...v2.24.5) (2027-01-01)


### Performance

* **deps:** update Cargo deps, upgrade fuser 0.23, and optimize zstd/zlib/Rust 1.101 ([#620](https://github.com/ifdotpy/layr/issues/620)) ([466e934](https://github.com/ifdotpy/layr/commit/466e9343826090dc36e19a7791e63defa40d4b9e))

## [2.24.4](https://github.com/ifdotpy/layr/compare/v2.24.3...v2.24.4) (2027-01-01)


### Bug Fixes

* **vfs:** Harden warm caches, FUSE snap/symlink mtimes, WAL probes, and sync costs ([#618](https://github.com/ifdotpy/layr/issues/618)) ([2149710](https://github.com/ifdotpy/layr/commit/21497101905191eb61d7f92b03daeb2dd3a09f91))

## [2.24.3](https://github.com/ifdotpy/layr/compare/v2.24.2...v2.24.3) (2027-01-01)


### Bug Fixes

* harden sync mirror-refs, memo ptrace, WAL checks, and CLI workflows ([#614](https://github.com/ifdotpy/layr/issues/614)) ([0ae88b7](https://github.com/ifdotpy/layr/commit/0ae88b7675aa38553832198d19caa2ab1578974f))

## [2.24.2](https://github.com/ifdotpy/layr/compare/v2.24.1...v2.24.2) (2026-12-31)


### Bug Fixes

* harden peer auth, node daemon, git remotes, pack GC, merges, and VFS rollback ([#612](https://github.com/ifdotpy/layr/issues/612)) ([61ff7c1](https://github.com/ifdotpy/layr/commit/61ff7c1272449191603391512b2d11c7d1cee43e))
* harden VFS journal, GC discovery, Git URLs, XChaCha20-Poly1305, and CRLF merge ([#608](https://github.com/ifdotpy/layr/issues/608)) ([a012f48](https://github.com/ifdotpy/layr/commit/a012f482f265bab26ad4e9a325286e9819e44682))

## [2.24.1](https://github.com/ifdotpy/layr/compare/v2.24.0...v2.24.1) (2026-12-31)


### Bug Fixes

* **cli:** add cache list, infer LAYR_HOME from cwd, and guard empty cache saves ([#609](https://github.com/ifdotpy/layr/issues/609)) ([371ea2a](https://github.com/ifdotpy/layr/commit/371ea2ad583c40d2dc4a352402ce2c809e251fd6))

## [2.24.0](https://github.com/ifdotpy/layr/compare/v2.23.7...v2.24.0) (2026-12-31)


### Features

* **git:** add Git SHA-256 (objectFormat=sha256) support ([#605](https://github.com/ifdotpy/layr/issues/605)) ([4896f07](https://github.com/ifdotpy/layr/commit/4896f0776ea857e061dee9b61a538ef6e128ecfb))
* **node:** add EIO peer retries, erofs-ro mounts, peer-wait-secs, and native cache action modes ([#607](https://github.com/ifdotpy/layr/issues/607)) ([8e4aeeb](https://github.com/ifdotpy/layr/commit/8e4aeebf9aa8e4db3f2b2925e494130fa833e68c))

## [2.23.7](https://github.com/ifdotpy/layr/compare/v2.23.6...v2.23.7) (2026-12-31)


### Bug Fixes

* fix run receipt freshness and key node cache by lockfiles ([#602](https://github.com/ifdotpy/layr/issues/602)) ([fca1501](https://github.com/ifdotpy/layr/commit/fca1501d9a446c9ae70fb898c2dd60ca87b75fff))

## [2.23.6](https://github.com/ifdotpy/layr/compare/v2.23.5...v2.23.6) (2026-12-31)


### Bug Fixes

* **cli:** clarify status head display and unify run summary line ([#601](https://github.com/ifdotpy/layr/issues/601)) ([a7cb3ab](https://github.com/ifdotpy/layr/commit/a7cb3ab57e4df1a26af4a3759f370321a8ad9b26))

## [2.23.5](https://github.com/ifdotpy/layr/compare/v2.23.4...v2.23.5) (2026-12-30)


### Performance

* **net:** evolve cross-device cache and transfer protocol to v2.2 with compile-time NetOp SSOT ([#599](https://github.com/ifdotpy/layr/issues/599)) ([a245407](https://github.com/ifdotpy/layr/commit/a245407c0b5a9bdb402b428c8e40c34decd51251))

## [2.23.4](https://github.com/ifdotpy/layr/compare/v2.23.3...v2.23.4) (2026-12-30)


### Bug Fixes

* **net:** raise remote run timeout with keepalive and deduplicate fast-forward updates ([#597](https://github.com/ifdotpy/layr/issues/597)) ([815ff57](https://github.com/ifdotpy/layr/commit/815ff5767396497d38636628295ca9bd0ce74cb5))
* warn on stale run lines, drop Node relocate gate, and add close aliases ([#596](https://github.com/ifdotpy/layr/issues/596)) ([d54e095](https://github.com/ifdotpy/layr/commit/d54e09528892f6d64fb0242ac08b244807b7d442))

## [2.23.3](https://github.com/ifdotpy/layr/compare/v2.23.2...v2.23.3) (2026-12-30)


### Bug Fixes

* fix field UX, FUSE3 fsmonitor, and Cargo incremental skip ([#594](https://github.com/ifdotpy/layr/issues/594)) ([7162335](https://github.com/ifdotpy/layr/commit/716233536c556e8743029f854854e396de69968d))

## [2.23.2](https://github.com/ifdotpy/layr/compare/v2.23.1...v2.23.2) (2026-12-30)


### Bug Fixes

* **core,cli:** point legacy layout migration guidance to exact v2.23.0 binary ([282bbd3](https://github.com/ifdotpy/layr/commit/282bbd30d940d1fe2cd5f644ccd79a8d3dfbce49))
* **core:** point legacy layout migration guidance to exact v2.23.0 binary ([#592](https://github.com/ifdotpy/layr/issues/592)) ([282bbd3](https://github.com/ifdotpy/layr/commit/282bbd30d940d1fe2cd5f644ccd79a8d3dfbce49))

## [2.23.1](https://github.com/ifdotpy/layr/compare/v2.23.0...v2.23.1) (2026-12-30)


### Bug Fixes

* harden layr-cc, peer circuits, 1:1 cost contracts, CI, and retire legacy layouts ([#589](https://github.com/ifdotpy/layr/issues/589)) ([c1d0541](https://github.com/ifdotpy/layr/commit/c1d05417290e8c8a4833222a4440d05a62eef5cb))

## [2.23.0](https://github.com/ifdotpy/layr/compare/v2.22.6...v2.23.0) (2026-12-28)


### Features

* **git:** list and import native-only Git refs and annotated tags ([#505](https://github.com/ifdotpy/layr/issues/505)) ([#587](https://github.com/ifdotpy/layr/issues/587)) ([431e89e](https://github.com/ifdotpy/layr/commit/431e89e336e01f8a03959d8c3844698a96c222bd))

## [2.22.6](https://github.com/ifdotpy/layr/compare/v2.22.5...v2.22.6) (2026-12-27)


### Bug Fixes

* **core:** do not disable pure-Rust index writes on inert filter config ([#585](https://github.com/ifdotpy/layr/issues/585)) ([0354510](https://github.com/ifdotpy/layr/commit/03545100effdadf9c92bf39b423bb1c0359eb207))

## [2.22.5](https://github.com/ifdotpy/layr/compare/v2.22.4...v2.22.5) (2026-12-26)


### Bug Fixes

* **macos:** reload launchd agents on stale LWCR after CLI update ([#583](https://github.com/ifdotpy/layr/issues/583)) ([b320b6a](https://github.com/ifdotpy/layr/commit/b320b6ace9248de4111ae71a0ed08086cc676d50))

## [2.22.4](https://github.com/ifdotpy/layr/compare/v2.22.3...v2.22.4) (2026-12-26)


### Bug Fixes

* **cli:** guard undo, compact status radar, clarify UX, and cut 4406 prod LOC ([#581](https://github.com/ifdotpy/layr/issues/581)) ([2b3ab50](https://github.com/ifdotpy/layr/commit/2b3ab50e875a244880832fb1a6cb311da82ee272))

## [2.22.3](https://github.com/ifdotpy/layr/compare/v2.22.2...v2.22.3) (2026-12-26)


### Performance

* **layrfs:** fast-only macOS FSKit shim, C ABI v3, and zero-inflate Git pack sizes ([#579](https://github.com/ifdotpy/layr/issues/579)) ([0c8ab1f](https://github.com/ifdotpy/layr/commit/0c8ab1f0138fc865bb13c2839cc5fa66ce88e689))

## [2.22.2](https://github.com/ifdotpy/layr/compare/v2.22.1...v2.22.2) (2026-12-26)


### Bug Fixes

* **core,cache:** fix nested Cargo globs, symlink undo, layer reroute isolation, and zero-grace gc sweep race ([#578](https://github.com/ifdotpy/layr/issues/578)) ([72da82f](https://github.com/ifdotpy/layr/commit/72da82f2ad2f1819faec233b3d4592d73cd665ab))
* **vfs:** List every LayrFS entry and read only dirty files on live lines ([#561](https://github.com/ifdotpy/layr/issues/561)) ([8b8bc88](https://github.com/ifdotpy/layr/commit/8b8bc88053a175716091a746ce332253720504e7))


### Performance

* **core,gc,cache:** pure-rust git index, donor cow fork, pinned pack reads, and zero-macro dedup ([#577](https://github.com/ifdotpy/layr/issues/577)) ([99136b9](https://github.com/ifdotpy/layr/commit/99136b9d8157c9d58d3e5305267726487a96d823))

## [2.22.1](https://github.com/ifdotpy/layr/compare/v2.22.0...v2.22.1) (2026-12-26)


### Performance

* **core:** optimize hot VCS/GC paths, deduplicate core ops, and tighten cost contracts ([efcfe35](https://github.com/ifdotpy/layr/commit/efcfe358d9316da59b294d03436704d6e8e8c3bc))

## [2.22.0](https://github.com/ifdotpy/layr/compare/v2.21.0...v2.22.0) (2026-12-26)


### Features

* **gc:** remove Git import packs that no project or line reaches ([#565](https://github.com/ifdotpy/layr/issues/565)) ([5631258](https://github.com/ifdotpy/layr/commit/56312586e105397f9a19b33650489aa30313371c))
* **git:** add reversible layr sys migrate-git for legacy per-line mirrors ([#574](https://github.com/ifdotpy/layr/issues/574)) ([fe0f41a](https://github.com/ifdotpy/layr/commit/fe0f41a51bb7c7a5038e5f464f33fe2868862dfc))
* **git:** share one project common.git ref store across locked line worktrees ([#573](https://github.com/ifdotpy/layr/issues/573)) ([934b561](https://github.com/ifdotpy/layr/commit/934b561c418e8d78921ed87214043f859a036b51))
* **lines:** Archive idle lines out of line walks and restore them byte for byte ([#557](https://github.com/ifdotpy/layr/issues/557)) ([bef7034](https://github.com/ifdotpy/layr/commit/bef7034cfbbb37e44956109e0a273ec0f55e97a3))
* **run:** add --timeout to wait for background runs without polling ([#554](https://github.com/ifdotpy/layr/issues/554)) ([8f8180e](https://github.com/ifdotpy/layr/commit/8f8180eb83137ce73abcef35d469d677b564b3ae))


### Bug Fixes

* **core:** eliminate GC races, enforce routing on pull, and simplify CLI/Tier-2 paths ([08498d0](https://github.com/ifdotpy/layr/commit/08498d01b81e82d96889715c340e08d77c25af2f))
* **fork:** pin the workspace root by handle instead of APFS birth time ([#558](https://github.com/ifdotpy/layr/issues/558)) ([f11c3bb](https://github.com/ifdotpy/layr/commit/f11c3bb1be18ccf582d23e53bec0efb2d14c27a3))
* Make main green on macOS and keep the node daemon's draining answer ([#569](https://github.com/ifdotpy/layr/issues/569)) ([9cc4e1a](https://github.com/ifdotpy/layr/commit/9cc4e1a34d4c6f8bda870981cbdb91fce3321456))
* **objects:** read early HTTP/1.1 response after NotConnected on macOS ([#572](https://github.com/ifdotpy/layr/issues/572)) ([21ce101](https://github.com/ifdotpy/layr/commit/21ce10103f555749400629c4ad51cbd30002ae7d))
* **remote:** refuse Cloud remotes scoped to another project; a drifted line holds back only its own ref ([#567](https://github.com/ifdotpy/layr/issues/567)) ([d9c855a](https://github.com/ifdotpy/layr/commit/d9c855a1c497b1792096f4f61cad6867d5b5a8a3))
* **vfs:** treat a live line's .git link through a symlinked LAYR_HOME as online ([#566](https://github.com/ifdotpy/layr/issues/566)) ([7f3f7d4](https://github.com/ifdotpy/layr/commit/7f3f7d44fdb2115fe0dc45838eb0474aedc39175))


### Performance

* **core:** Open the project database once per command and find the line without opening every project ([#570](https://github.com/ifdotpy/layr/issues/570)) ([bde25b8](https://github.com/ifdotpy/layr/commit/bde25b8352d07677feba162778a0e921d5b5e80f))
* **git:** import --from-git history as one verified pack instead of loose objects ([#562](https://github.com/ifdotpy/layr/issues/562)) ([ac7cb88](https://github.com/ifdotpy/layr/commit/ac7cb8896044d69805a9bcbb58f02f90526a3765))
* **status:** cache fresh files on the filesystem clock and seed forks ([#555](https://github.com/ifdotpy/layr/issues/555)) ([4198613](https://github.com/ifdotpy/layr/commit/419861342570e5b1201ca23a51f03c803e2e12a2))
* **status:** decide stale sibling overlaps from recorded write activity ([#556](https://github.com/ifdotpy/layr/issues/556)) ([df7765c](https://github.com/ifdotpy/layr/commit/df7765ca3747fd9bc0b18b87c6d5959f9f458bc6))

## [2.21.0](https://github.com/ifdotpy/layr/compare/v2.20.2...v2.21.0) (2026-12-25)


### Features

* **cache:** line-local CoW reflink adoption, land promotion, and reachability GC ([#552](https://github.com/ifdotpy/layr/issues/552)) ([0f83fa3](https://github.com/ifdotpy/layr/commit/0f83fa3b325ee924bea72c29f13c55543f715732))


### Bug Fixes

* **cache:** preserve Cargo env-dep values and invalidate stale units on relocate ([#544](https://github.com/ifdotpy/layr/issues/544)) ([7306fdd](https://github.com/ifdotpy/layr/commit/7306fdd1aebcf265e05a7b37c51f067f85b2b016))
* **cli:** use canonical layr trust remote add hints and reject empty-host git:/// URLs ([#553](https://github.com/ifdotpy/layr/issues/553)) ([e9ce408](https://github.com/ifdotpy/layr/commit/e9ce4085f228100c03d645d24925f9d5e9b0d276))

## [2.20.2](https://github.com/ifdotpy/layr/compare/v2.20.1...v2.20.2) (2026-12-25)


### Bug Fixes

* **git:** exclude managed cache symlinks in git info/exclude and list captured files in snap ([#549](https://github.com/ifdotpy/layr/issues/549)) ([9db0509](https://github.com/ifdotpy/layr/commit/9db0509bafcc0f7aa0e3d4412bbffcf6abb5542c))

## [2.20.1](https://github.com/ifdotpy/layr/compare/v2.20.0...v2.20.1) (2026-12-25)


### Bug Fixes

* **git:** fail closed on native Git HEAD drift and import origin in --from-git ([#547](https://github.com/ifdotpy/layr/issues/547)) ([686fddd](https://github.com/ifdotpy/layr/commit/686fdddab3e46befeae6ed089cd6c0d257a342b5))

## [2.20.0](https://github.com/ifdotpy/layr/compare/v2.19.1...v2.20.0) (2026-12-25)


### Features

* **cache:** upgrade to Rust 1.101.0, simplify Cargo adapter, and improve cache save diagnostics ([#545](https://github.com/ifdotpy/layr/issues/545)) ([102616b](https://github.com/ifdotpy/layr/commit/102616becb9a62ced26065c670e1ec1be88e4303))

## [2.19.1](https://github.com/ifdotpy/layr/compare/v2.19.0...v2.19.1) (2026-12-24)


### Bug Fixes

* **cache:** preserve APFS dir mtimes and achieve 100% fresh Cargo forks ([#542](https://github.com/ifdotpy/layr/issues/542)) ([b099c88](https://github.com/ifdotpy/layr/commit/b099c88d143ca3ec0fd7e4b98d410ea22ca508d0))

## [2.19.0](https://github.com/ifdotpy/layr/compare/v2.18.1...v2.19.0) (2026-12-24)


### Features

* **cache:** support Chromium M160 flags, PATH-free clang keys, single-pass -E, and cache seed-cc ([#540](https://github.com/ifdotpy/layr/issues/540)) ([783c2b1](https://github.com/ifdotpy/layr/commit/783c2b15b345848eb5e53835c26cf4e54aa93c41))

## [2.18.1](https://github.com/ifdotpy/layr/compare/v2.18.0...v2.18.1) (2026-12-21)


### Bug Fixes

* **gc:** coordinate packfile GC with push_epoch, pins, and shared ObjectPool ([#538](https://github.com/ifdotpy/layr/issues/538)) ([50169a2](https://github.com/ifdotpy/layr/commit/50169a2672d6ad63cff106396f37b7c9366b9088))

## [2.18.0](https://github.com/ifdotpy/layr/compare/v2.17.3...v2.18.0) (2026-12-20)


### Features

* **storage:** add immutable packfile store, adaptive NBD read-ahead, NVMe LRU limits, atomic pool stats, and project deletion ([#536](https://github.com/ifdotpy/layr/issues/536)) ([9415129](https://github.com/ifdotpy/layr/commit/94151293fa069f9aa8fb996d39f068b02efac590))

## [2.17.3](https://github.com/ifdotpy/layr/compare/v2.17.2...v2.17.3) (2026-12-20)


### Performance

* **gc:** make peer GC non-blocking and skip decompressing RAW1 leaf blobs ([#534](https://github.com/ifdotpy/layr/issues/534)) ([1f1dc56](https://github.com/ifdotpy/layr/commit/1f1dc5605c7020e41798a1581c22469da1e5d245))

## [2.17.2](https://github.com/ifdotpy/layr/compare/v2.17.1...v2.17.2) (2026-12-20)


### Bug Fixes

* **cache:** scope Cargo watch roots, self-verify legacy Node caches, count git objects, and remove legacy v1 migrator ([#526](https://github.com/ifdotpy/layr/issues/526)) ([bbe993c](https://github.com/ifdotpy/layr/commit/bbe993ce2dcd0fcba0f125b714080d31af53d374))

## [2.17.1](https://github.com/ifdotpy/layr/compare/v2.17.0...v2.17.1) (2026-12-19)


### Bug Fixes

* **cli:** remove duplicate snapshotter Clap args in daemon start ([#531](https://github.com/ifdotpy/layr/issues/531)) ([5a6a225](https://github.com/ifdotpy/layr/commit/5a6a225f6ac4bfd67a2d970ec047e5ed66d4eaa8))
* **cli:** remove duplicate snapshotter Clap args in daemon start and add debug_assert test ([5a6a225](https://github.com/ifdotpy/layr/commit/5a6a225f6ac4bfd67a2d970ec047e5ed66d4eaa8))

## [2.17.0](https://github.com/ifdotpy/layr/compare/v2.16.3...v2.17.0) (2026-12-19)


### Features

* **cache:** unify cache volumes, NodeImageEngine, MountLease, and peer StorePolicy ([#529](https://github.com/ifdotpy/layr/issues/529)) ([cf6d474](https://github.com/ifdotpy/layr/commit/cf6d474a27df2645daba1a24da0b46f37760878f))

## [2.16.3](https://github.com/ifdotpy/layr/compare/v2.16.2...v2.16.3) (2026-12-19)


### Bug Fixes

* **daemon:** restart on autoupdate and skip idle sync work ([#527](https://github.com/ifdotpy/layr/issues/527)) ([06f8ae0](https://github.com/ifdotpy/layr/commit/06f8ae0cec3fd5ef4c65bf81e0ee77907f1edf8a))

## [2.16.2](https://github.com/ifdotpy/layr/compare/v2.16.1...v2.16.2) (2026-12-19)


### Bug Fixes

* **cache:** accept layr-node mounts/pods/&lt;id&gt; overlay path and raise NBD timeout to 120s ([#524](https://github.com/ifdotpy/layr/issues/524)) ([bebf9c1](https://github.com/ifdotpy/layr/commit/bebf9c131cfdf3070bbdee93c9e7f0597e725328))

## [2.16.1](https://github.com/ifdotpy/layr/compare/v2.16.0...v2.16.1) (2026-12-19)


### Bug Fixes

* **cache,gc:** allow EROFS save over node overlay mounts, self-heal corrupt cache entries, and add peer disk quotas ([7ef7a67](https://github.com/ifdotpy/layr/commit/7ef7a6749f95d7012bbcc333a532aa35f2825a81))
* **cache:** allow EROFS save over node overlay mounts, self-heal corrupt cache GC, and add peer disk quotas ([#522](https://github.com/ifdotpy/layr/issues/522)) ([7ef7a67](https://github.com/ifdotpy/layr/commit/7ef7a6749f95d7012bbcc333a532aa35f2825a81))

## [2.16.0](https://github.com/ifdotpy/layr/compare/v2.15.1...v2.16.0) (2026-12-19)


### Features

* **cache:** simplify cache proof, add 2.15.x compat, and optimize FUSE3 ([#520](https://github.com/ifdotpy/layr/issues/520)) ([4711837](https://github.com/ifdotpy/layr/commit/471183737566428f821ba9ba002edf45b0ca003d))

## [2.15.1](https://github.com/ifdotpy/layr/compare/v2.15.0...v2.15.1) (2026-12-18)


### Bug Fixes

* **net:** pin active push objects against concurrent peer GC ([#518](https://github.com/ifdotpy/layr/issues/518)) ([f7e836c](https://github.com/ifdotpy/layr/commit/f7e836cb5cb9821e4237ddd3e1320516bd967ba6))

## [2.15.0](https://github.com/ifdotpy/layr/compare/v2.14.5...v2.15.0) (2026-12-18)


### Features

* **workspace:** remove Layr v1 and promote v2 workspace to repository root ([f6b82cb](https://github.com/ifdotpy/layr/commit/f6b82cba5e9c60d9b7165b72d064ced0647dd842))

## [2.14.5](https://github.com/ifdotpy/layr/compare/v2.14.4...v2.14.5) (2026-12-17)


### Bug Fixes

* **v2:** prune closed-line Git refs safely, enforce strict --json barrier, and whitelist Chromium layr-cc CREL/vectorize flags ([9fa4587](https://github.com/ifdotpy/layr/commit/9fa45874475d6eef01f798a9ae4a3692b9b71aca))

## [2.14.4](https://github.com/ifdotpy/layr/compare/v2.14.3...v2.14.4) (2026-12-17)


### Bug Fixes

* **v2:** harden Git drift guard, subproject Node cache gate, O(1) close, and layr-cc unwind flags ([75fe8d4](https://github.com/ifdotpy/layr/commit/75fe8d456c3ca377ebbad7e789183d2a8128cedb))

## [2.14.3](https://github.com/ifdotpy/layr/compare/v2.14.2...v2.14.3) (2026-12-16)


### Performance

* **v2:** whitelist Chromium layr-cc codegen/ISA flags and deduplicate CLI/cache/net ([649277b](https://github.com/ifdotpy/layr/commit/649277b10103a4af87a8686c07e095e37d0082bb))

## [2.14.2](https://github.com/ifdotpy/layr/compare/v2.14.1...v2.14.2) (2026-12-16)


### Bug Fixes

* **v2:** preserve warm caches across symlinks, fold stale overlaps, and harden snap amend ([853453d](https://github.com/ifdotpy/layr/commit/853453dcdb72553c36c7eb706cccbe0e644ae7eb))

## [2.14.1](https://github.com/ifdotpy/layr/compare/v2.14.0...v2.14.1) (2026-12-16)


### Performance

* **v2:** fix ahead count, optimize pickaxe/fork/work-run, add full runtime cost matrix, and shrink net LOC ([a567d18](https://github.com/ifdotpy/layr/commit/a567d1834d2aebc792cd3ab61ef140c434ce8484))

## [2.14.0](https://github.com/ifdotpy/layr/compare/v2.13.4...v2.14.0) (2026-12-15)


### Features

* **cache:** shard adapters into folder SSOT with runtime version gates, L0 corpus and canary-v2 ([c8232b2](https://github.com/ifdotpy/layr/commit/c8232b23c7149793cc7d6017febede5959620865))
* **cost:** add deterministic Cost counters, --cost-out and cost contracts ([bd0af40](https://github.com/ifdotpy/layr/commit/bd0af40c58b8dd7d44d6bd9e0b245f525233763f))


### Performance

* **v2:** eliminate gc/fork/work bottlenecks, enforce clean land, and align CLI/MCP ([a7cc825](https://github.com/ifdotpy/layr/commit/a7cc825cd024ccdcd1fdb24ca91b0e07743563f1))

## [2.13.4](https://github.com/ifdotpy/layr/compare/v2.13.3...v2.13.4) (2026-12-15)


### Bug Fixes

* Keep warm caches across symlinks and harden FUSE3 close ([#509](https://github.com/ifdotpy/layr/issues/509)) ([bce2dc7](https://github.com/ifdotpy/layr/commit/bce2dc70abf68243979625f71da85e0963a373d0))

## [2.13.3](https://github.com/ifdotpy/layr/compare/v2.13.2...v2.13.3) (2026-12-15)


### Bug Fixes

* **cache:** Keep an exact cache fresh when an ancestor cache has folders ([#506](https://github.com/ifdotpy/layr/issues/506)) ([8e0c269](https://github.com/ifdotpy/layr/commit/8e0c269535fe7da52b0cb5301baa5c165b96accc))

## [2.13.2](https://github.com/ifdotpy/layr/compare/v2.13.1...v2.13.2) (2026-12-15)


### Bug Fixes

* **cache:** Cache compiles with -frtti, -fstrict-aliasing and other opposite flags in layr-cc ([#502](https://github.com/ifdotpy/layr/issues/502)) ([0ae688f](https://github.com/ifdotpy/layr/commit/0ae688f9ce381eafe4b0aa37d851af2c7036680b))
* Drop a duplicate commit in rebase when the target edited the same lines again ([#503](https://github.com/ifdotpy/layr/issues/503)) ([cd5659c](https://github.com/ifdotpy/layr/commit/cd5659cc2f4ca7ffd3d0b8088ac92a32c33b79f0))

## [2.13.1](https://github.com/ifdotpy/layr/compare/v2.13.0...v2.13.1) (2026-12-15)


### Bug Fixes

* **cache:** Keep an exact cache fresh when an ancestor cache is empty ([#500](https://github.com/ifdotpy/layr/issues/500)) ([537d8cd](https://github.com/ifdotpy/layr/commit/537d8cd27307a0e62ec4a1812291e19ce8938220))

## [2.13.0](https://github.com/ifdotpy/layr/compare/v2.12.0...v2.13.0) (2026-12-15)


### Features

* Guard branch refs against received pushes and refuse amends of held commits ([#498](https://github.com/ifdotpy/layr/issues/498)) ([1811428](https://github.com/ifdotpy/layr/commit/181142850e717dd02455f16259e529f34ea51907))

## [2.12.0](https://github.com/ifdotpy/layr/compare/v2.11.3...v2.12.0) (2026-12-15)


### Features

* Skip unchanged continuous sync exchanges with ETag and push digest ([#494](https://github.com/ifdotpy/layr/issues/494)) ([2738e95](https://github.com/ifdotpy/layr/commit/2738e951d33ff9bf1d506bcba07ff849c4d4a2ff))

## [2.11.3](https://github.com/ifdotpy/layr/compare/v2.11.2...v2.11.3) (2026-12-15)


### Bug Fixes

* Add --no-stop-on-conflicts to rebase, cherry-pick, revert and stash pop ([#492](https://github.com/ifdotpy/layr/issues/492)) ([4b04413](https://github.com/ifdotpy/layr/commit/4b04413c9bb0844127bb5b628162f488eddce747))

## [2.11.2](https://github.com/ifdotpy/layr/compare/v2.11.1...v2.11.2) (2026-12-15)


### Bug Fixes

* **cache:** Cache Blink compiles with -Xclang -sys-header-deps in layr-cc ([#490](https://github.com/ifdotpy/layr/issues/490)) ([c9e9b79](https://github.com/ifdotpy/layr/commit/c9e9b79e789a89edd3bb0e2f79fa0db551d921a3))

## [2.11.1](https://github.com/ifdotpy/layr/compare/v2.11.0...v2.11.1) (2026-12-14)


### Bug Fixes

* Stop cherry-pick, revert and stash pop on new conflicts like rebase ([#488](https://github.com/ifdotpy/layr/issues/488)) ([7878d6b](https://github.com/ifdotpy/layr/commit/7878d6b2823541993a35c1f901a9f20d92fa36a2))

## [2.11.0](https://github.com/ifdotpy/layr/compare/v2.10.0...v2.11.0) (2026-12-14)


### Features

* Add opt-in cache eviction, run state sweep and per-cache source timestamps ([#486](https://github.com/ifdotpy/layr/issues/486)) ([5a14bb3](https://github.com/ifdotpy/layr/commit/5a14bb349a7acbae03f1bc2b630dd3a6ddb05301))

## [2.10.0](https://github.com/ifdotpy/layr/compare/v2.9.10...v2.10.0) (2026-12-14)


### Features

* Support merge=union from .gitattributes for append-only files ([#484](https://github.com/ifdotpy/layr/issues/484)) ([1f70a6d](https://github.com/ifdotpy/layr/commit/1f70a6d57e5fe538cf515ec4a095757b5bce7b34))

## [2.9.10](https://github.com/ifdotpy/layr/compare/v2.9.9...v2.9.10) (2026-12-14)


### Bug Fixes

* Add opt-in stop on rebase conflicts and cache Objective-C compiles in layr-cc ([#482](https://github.com/ifdotpy/layr/issues/482)) ([a1fee25](https://github.com/ifdotpy/layr/commit/a1fee25088378d81488cbf38055a64cc629657a4))

## [2.9.9](https://github.com/ifdotpy/layr/compare/v2.9.8...v2.9.9) (2026-12-14)


### Bug Fixes

* **cache:** Relocate only Cargo's own dep-info and invalidate one unit on a bad file ([#480](https://github.com/ifdotpy/layr/issues/480)) ([626c140](https://github.com/ifdotpy/layr/commit/626c1406f049ab64e84fb76024780cfb6d3f8df8))

## [2.9.8](https://github.com/ifdotpy/layr/compare/v2.9.7...v2.9.8) (2026-12-14)


### Bug Fixes

* **cache:** Cache Chromium compile commands in layr-cc and report passthrough reasons ([#478](https://github.com/ifdotpy/layr/issues/478)) ([679f4db](https://github.com/ifdotpy/layr/commit/679f4db2e26ecb74e194cb044ddb7a1ad518a53c))

## [2.9.7](https://github.com/ifdotpy/layr/compare/v2.9.6...v2.9.7) (2026-12-14)


### Bug Fixes

* **vfs:** make live close, offline recovery, and cache retirement non-blocking ([b8d27b8](https://github.com/ifdotpy/layr/commit/b8d27b82eb46f7812c89e303d5e898dbae6a0a93))

## [2.9.6](https://github.com/ifdotpy/layr/compare/v2.9.5...v2.9.6) (2026-12-13)


### Bug Fixes

* **git:** Keep local main in sync across line workspaces ([61a3e53](https://github.com/ifdotpy/layr/commit/61a3e534316e28b23fa63c7ee3fc6b5f0c2837df))


### Performance

* **status:** reuse commit parents across sibling merge-base walks ([a671ef8](https://github.com/ifdotpy/layr/commit/a671ef83eb2605f0c62eab2571889169173489d8))

## [2.9.5](https://github.com/ifdotpy/layr/compare/v2.9.4...v2.9.5) (2026-12-13)


### Bug Fixes

* **v2:** Keep Git tracking refs current and recover interrupted workspace operations ([baa1579](https://github.com/ifdotpy/layr/commit/baa157903ef4909cbe006d29cf669dcafeb94e9e))

## [2.9.4](https://github.com/ifdotpy/layr/compare/v2.9.3...v2.9.4) (2026-12-13)


### Performance

* **v2:** Isolate failure-inducing edits and compare compiler diagnostics on frozen inputs ([484c9ab](https://github.com/ifdotpy/layr/commit/484c9ab1fad0e43a5b247b98c181b142135ca119))

## [2.9.3](https://github.com/ifdotpy/layr/compare/v2.9.2...v2.9.3) (2026-12-13)


### Bug Fixes

* **cache:** Isolate compiler daemon sockets by Layr version ([0bcf0ef](https://github.com/ifdotpy/layr/commit/0bcf0ef0ffebef74461fc8ef44300b0a9b761c03))
* **v2:** Preserve FSKit work and resolve macOS cache inputs consistently ([7dea77a](https://github.com/ifdotpy/layr/commit/7dea77affdc71f7181cf92a886c390480ebe327e))


### Performance

* **cache:** Restore direct hits for Clang framework searches ([2f23e43](https://github.com/ifdotpy/layr/commit/2f23e432464188780daa7a01fde0b8ad7983f0df))

## [2.9.2](https://github.com/ifdotpy/layr/compare/v2.9.1...v2.9.2) (2026-12-13)


### Features

* **cache:** Validate build inputs and restart the host without interrupting mounts ([261b919](https://github.com/ifdotpy/layr/commit/261b9192f997f55a6d90080473cbbb4a1f2e640f))

## [2.9.1](https://github.com/ifdotpy/layr/compare/v2.9.0...v2.9.1) (2026-12-12)


### Bug Fixes

* **v2:** Preserve work inputs and verify checks before landing ([6d89283](https://github.com/ifdotpy/layr/commit/6d89283c861010a76cdc881d91626014e9c72ed7))

## [2.9.0](https://github.com/ifdotpy/layr/compare/v2.8.0...v2.9.0) (2026-12-12)


### Features

* **v2:** Run working snapshots in the background, compare metrics and artifacts, preview merges and read diff hunks ([5c6dc58](https://github.com/ifdotpy/layr/commit/5c6dc58e629c853d735149d280f3baebf7414820))


### Bug Fixes

* **v2:** Isolate forked builds, batch status queries and retain failed runs ([a988376](https://github.com/ifdotpy/layr/commit/a988376edabc024af0d1abfff496974070ed2f1d))

## [2.8.0](https://github.com/ifdotpy/layr/compare/v2.7.1...v2.8.0) (2026-12-12)


### Features

* **v2:** write project git remotes into line .git/config and restore git.origin ([#464](https://github.com/ifdotpy/layr/issues/464)) ([091936f](https://github.com/ifdotpy/layr/commit/091936f176907da4e818f5a258c93ad9ac4328c4))

## [2.3.1](https://github.com/ifdotpy/layr/compare/v2.3.0...v2.3.1) (2026-12-07)

### Performance

* **erofs,node:** extend background `hot_data_chunks` prefetch to cover Tier-0 + Tier-1 Cargo metadata (`.fingerprint/**`, `*.rmeta`, `*.d`, build outputs) up to `+256 MiB` with 6-way concurrent async HTTP/2 streaming on mount
* **cli:** add `--role <local|peer|node>` filter to `layr daemon status` for strict cluster node-daemon readiness probes

## [2.2.0](https://github.com/ifdotpy/layr/compare/v2.1.5...v2.2.0) (2026-12-06)

### Performance

* **node:** replace blocking per-fault prefetch in `ChunkedBlockDevice` with an async coalescing HTTP/2 `batch-get` actor (1.2 ms micro-batching up to 32 chunks, full single-flight dedup across demand + prefetched neighbors, parallel `rayon` zstd decode, and async background NVMe persistence off the NBD critical path)
* **nbd:** dispatch NBD `READ`s on Tokio's high-concurrency blocking pool instead of starving `rayon` compute threads and tune `/sys/block/nbdX/queue/{read_ahead_kb=1024,nr_requests=256}`
* **erofs:** pack EROFS file data blocks by Cargo hotness tier (`.fingerprint/**` -> `*.rmeta`/`*.d` -> `*.rlib`/libs -> binaries) and stream Tier-0 hot chunks (`hot_data_chunks`) asynchronously on mount
* **daemon:** add 5s TTL metadata snapshot cache and persistent `PeerClient` reuse in `layr-node-daemon` for sub-50ms `shared_ro_hit` mounts

## [2.1.5](https://github.com/ifdotpy/layr/compare/v2.1.4...v2.1.5) (2026-12-06)

### Bug Fixes

* **memo:** use `ObjectId::hash_tagged(b"RAW1", ...)` matching `ObjectPool::put_blob` for cross-pod `layr peer serve` `action_cache` attestations

## [2.1.4](https://github.com/ifdotpy/layr/compare/v2.1.3...v2.1.4) (2026-12-06)

### Bug Fixes

* **memo:** compute tagged blob `ObjectId::hash_tagged(b"blob", ...)` when publishing attestations to `layr peer serve` `/v2/projects/{project}/action/{key}`, fixing cross-pod remote memo hits

## [2.1.3](https://github.com/ifdotpy/layr/compare/v2.1.1...v2.1.3) (2026-12-06)

### Bug Fixes

* **memo:** add `PTRACE_O_TRACEEXEC` and suppress synthetic post-`execve` `SIGTRAP` in Linux `seccomp-ptrace` VFS tracer so traced child commands run to completion instead of exiting with signal 5 (133)

## [2.1.1](https://github.com/ifdotpy/layr/compare/v2.1.0...v2.1.1) (2026-12-06)

### Bug Fixes

* **node:** use `layr_net::protocol::BATCH_KIND_BLOB` (`1`) instead of `0` in `layr-node` `batch_get` / `batch_put` calls (`block_store`, `daemon`, `image`, `debug`) so `layr-node-daemon`, `layr image compose`, and `layr debug freeze/restore` exchange chunk frames cleanly with `layr peer serve`

## [2.1.0](https://github.com/ifdotpy/layr/compare/v2.0.27...v2.1.0) (2026-12-06)

### Features

* **node (Phase 1):** add `layr-node` crate and `layr node serve|mount|unmount|freeze|status`, `layr cache save --erofs|--erofs-only`, and `layr cache save-ext4` for instant `<100ms` lazy-paged `EROFS + NBD + overlayfs` mounts (shared RO kernel page cache across pods with uniform superblock `build_time`), writable 64 KiB block-CoW `ext4` mounts (`PGDATA` / datasets), and 32-byte `freeze` job handoffs
* **image & snapshotter (Phase 2):** add zero-Docker `layr image compose` (compiles layers directly into 64 KiB chunked EROFS CAS + pushes 2 KiB OCI v1.1 manifest with `containerd.io/snapshot/layr.*` annotations) and pure-Rust gRPC `layr snapshotter serve` (`containerd.services.snapshots.v1.Snapshots` proxy snapshotter)
* **memo & debug (Phase 3):** add `layr memo run` (sound VFS memoization with Linux unprivileged `SECCOMP_RET_TRACE` + `ptrace` read/`ENOENT`/dir tracing + Ed25519 cryptographic attestation stored on `layr-peer`) and `layr debug freeze|restore` for instant signed crash-state snapshots

## [2.0.26](https://github.com/ifdotpy/layr/compare/v2.0.25...v2.0.26) (2026-12-06)

### Bug Fixes

* **cache:** raise `CargoAdapter::sweep` live sibling window from 30m to 7 days and preserve units whose `mtime` matches `.layr-cache-meta.json`'s `baseline_mtime`, preventing `--sweep` from ping-pong-evicting untouched cache-hit sibling feature/host-target units between warm runs

## [2.0.25](https://github.com/ifdotpy/layr/compare/v2.0.24...v2.0.25) (2026-12-06)

### Bug Fixes

* **cache:** pin `CargoFileKind::Artifact` (and retained `CMakeCache.txt`) uniformly to `baseline` in `CargoAdapter::relocate` (with read-only fd fallback for `futimens`) so `build_script_build` outputs/timestamps are never strictly newer than earlier-built `deps/*.rmeta`/`*.rlib` artifacts (`dependency on 'build_script_build' is newer than we are`), restoring 100% Cargo incremental cache hits

## [2.0.24](https://github.com/ifdotpy/layr/compare/v2.0.23...v2.0.24) (2026-12-06)

### Features

* **cache,cli:** add `layr cache save --workspace <dir>` so CI warm-up jobs build and save in-place inside the exact same Git workspace path as PR jobs (eliminating `layr init --from-git` on warm-up jobs and preserving 100% Cargo incremental fingerprint parity with zero path relocation)

## [2.0.23](https://github.com/ifdotpy/layr/compare/v2.0.22...v2.0.23) (2026-12-06)

### Bug Fixes

* **cache:** preserve multi-feature/multi-target Cargo units built within the same session (30m live window) in `CargoAdapter::sweep` while removing matching `build/<crate>-<hash>` directories for genuinely stale evicted units; relocate classic `build/<crate>-<hash>/{output,root-output}` paths and remove stale `CMakeCache.txt` files pointing at `old_root` during `CargoAdapter::relocate`

## [2.0.22](https://github.com/ifdotpy/layr/compare/v2.0.21...v2.0.22) (2026-12-06)

### Features

* **cache,net,cli:** add single-pass in-place `layr cache fetch-warm` (streams and BLAKE3-verifies blobs once directly into `<workspace>/<cache_path>` with zero local `ObjectPool` writes, Git-native commit ancestry + source mtime sync, and no `layr init --from-git` source copy)
* **cli:** add native retention and background GC flags to `layr peer serve` (`--keep-cache-entries`, `--gc-interval-secs`, `--gc-grace-secs`), background OS page-cache prewarm (`--prewarm-pool` with `posix_fadvise(POSIX_FADV_WILLNEED)` capped at 80% of cgroup memory limit), clean `SIGTERM` handling, `layr cache save --sweep`, and `layr push --caches --keep-cache-entries N` for S3 `meta.json` retention

## [2.0.21](https://github.com/ifdotpy/layr/compare/v2.0.20...v2.0.21) (2026-12-05)

### Performance Improvements

* **cache,core:** add `LAYR_CACHE_DIRECT_UNPACK=1` to unpack warm caches straight into the line's native cache directory (skipping duplicate `_unpacked` writes and failed `FICLONE` copies on non-reflink filesystems such as ext4), and parallelize `import_git_objects_batch` and `materialize_line_layers` with `rayon`

## [2.0.20](https://github.com/ifdotpy/layr/compare/v2.0.19...v2.0.20) (2026-12-05)

### Bug Fixes

* **cas:** store `pending_from_heads_json` directly inside the `lines` SQLite table in the exact same `IMMEDIATE` CAS transaction as `layer_heads_json` and `refs.target_oid` (eliminating torn JSON marker files, status-vs-CAS races, and losing-writer unlinks), clear it via CAS on `layer_heads_json`, propagate non-`NotFound` tracked-file removal errors in `sync_line_workspace_from_trees`, and preserve local deletions of unchanged tracked files during workspace replay

## [2.0.19](https://github.com/ifdotpy/layr/compare/v2.0.18...v2.0.19) (2026-12-05)

### Performance Improvements

* **net:** pipeline LBP1 `batch-get` and `batch-put` across up to 16 concurrent HTTP streams (`LAYR_SYNC_CONCURRENCY`), offload zstd decompression, BLAKE3 hash verification, and object-pool I/O to `spawn_blocking` + `rayon::par_iter()` on both client and `PeerServer`, stream-read `batch-put` chunks on demand instead of buffering the full object pool in RAM, raise `batch-get` cap to `48 MiB`, and enable `pool_max_idle_per_host(64)` + `TCP_NODELAY`

## [2.0.18](https://github.com/ifdotpy/layr/compare/v2.0.17...v2.0.18) (2026-12-05)

### Bug Fixes

* **git:** preserve staged `.git/index` changes on the first refresh after upgrading (`diff-index --cached --quiet` check before `read-tree --reset` at unchanged HEAD), fail closed on stale `layr-index-synced` marker removal errors, and detect concurrent identical-candidate installs via `git push --porcelain` (`=` status)
* **cas:** record a durable per-line workspace-sync-pending marker before atomic DB CAS in `finish_prepared_merge` and `atomic_merge_with_warm_cache_cas` and auto-repair on next access (`status` / `commit` / `merge`) if a post-CAS workspace or `.git` write fails; fail closed on malformed ref/head OIDs inside `refresh_line_git`

## [2.0.17](https://github.com/ifdotpy/layr/compare/v2.0.16...v2.0.17) (2026-12-05)

### Bug Fixes

* **git:** write `.git/layr-index-synced` marker only after both `git read-tree --reset` and `git update-index --refresh` succeed so a same-OID retry after a missing-index/failed-refresh never skips index synchronization; distinguish already-present candidate in leased push diagnostics
* **cli,core:** fail closed on `pull` ancestry/status errors, FUSE3 `line new` malformed main heads, and `undo` workspace restore errors; harden concurrent SQLite CAS and index-retry tests

## [2.0.16](https://github.com/ifdotpy/layr/compare/v2.0.15...v2.0.16) (2026-12-05)

### Bug Fixes

* **git:** defer writing `refs/heads/<branch>` in `.git` until after `git read-tree --reset` and `git update-index --refresh` succeed so a same-OID retry never skips a stale index, and accept `update-index --refresh` exit 1 only when stderr is empty and every stdout line explicitly reports `: needs update`
* **cas:** execute atomic SQLite `IMMEDIATE` CAS transactions in `finish_prepared_merge` and `atomic_merge_with_warm_cache_cas` before mutating working-tree files on disk (after `check_tree_transition_safe`), so a lost CAS leaves both the DB and working tree untouched with zero rollback path
* **cli:** fail closed on malformed advertised ref OIDs and remaining `refresh_line_git` / `sync_line_workspace_from_trees` error paths in `run`, `pull`, `clone`, `init --from-git`, and `undo`

## [2.0.15](https://github.com/ifdotpy/layr/compare/v2.0.14...v2.0.15) (2026-12-05)

### Features

* **cas:** add `--expect` / `--expect-head` expected target OID compare-and-swap across protected `layr merge`, merge queue (`layr merge --queue --expect`, `layr change open --expect`, `layr queue add --expect`), and `layr push --expect` (server-side `--force-with-lease` + `merge-base --is-ancestor` fast-forward guard + `ls-remote` pre-check and post-push readback); report full checked & installed candidate OID on success

### Bug Fixes

* **git:** fail closed when `git read-tree --reset`, `git update-index -q --refresh`, or ephemeral run `.git` setup fails instead of silently discarding Git subprocess errors

## [2.0.14](https://github.com/ifdotpy/layr/compare/v2.0.13...v2.0.14) (2026-12-05)

### Bug Fixes

* **git:** read `prev_oid` before updating `refs/heads/*` in `sync_line_dot_git_with_alternates` so subsequent `layr commit`s actually trigger `git read-tree --reset` and keep `git status --porcelain` clean

## [2.0.13](https://github.com/ifdotpy/layr/compare/v2.0.12...v2.0.13) (2026-12-05)

### Bug Fixes

* **git:** use `git read-tree --reset` + `update-index -q --refresh` in `sync_line_dot_git_with_alternates` so `git status --porcelain` and `git diff-index` stay clean immediately after `layr commit`, `layr merge`, and `layr pull`

## [2.0.12](https://github.com/ifdotpy/layr/compare/v2.0.11...v2.0.12) (2026-12-05)

### Bug Fixes

* **cache:** preserve the leaf directory name of `decl.path` under `<project>/caches/<scope>/<cname>/<leaf>` (e.g. `.../npm_react_host/node_modules`) so Node.js CommonJS `realpath()` module resolution finds sibling packages through managed cache symlinks

## [2.0.11](https://github.com/ifdotpy/layr/compare/v2.0.10...v2.0.11) (2026-12-05)

### Bug Fixes

* **git:** populate `.git/index` via `git read-tree` inside `sync_line_dot_git_with_alternates` so `git ls-files` and `git status` reflect tracked files cleanly in native lines
* **run:** materialize `.git` (with populated `.git/index`) inside native `layr run` workspaces to match FUSE3 `layr run` parity across macOS and Linux

## [2.0.10](https://github.com/ifdotpy/layr/compare/v2.0.9...v2.0.10) (2026-12-05)

### Bug Fixes

* **cli:** fix `layr protect` (no arguments) SQL column name (`checks_json`, not `required_checks_json`) reported in `occam-tech/attar#164`

## [2.0.9](https://github.com/ifdotpy/layr/compare/v2.0.8...v2.0.9) (2026-12-05)

### Features

* **layers:** implement ADR-0009 Git-backed stacked access layers (`visibility = "git"`, dedicated Git remote per layer, downward-only `Layr-Base:` commit trailer, generalized cross-layer commit-message leak guard)
* **sync:** add graceful partial clone/pull skipping unauthorized or unreachable Git-backed access layers cleanly while mounting all authorized layers into one working tree
* **config:** support per-project `[remotes.<name>]` in `layr.toml` (`layr remote add --local`) with project-over-global precedence
* **ci:** add reusable `.github/actions/layr-cache` composite GitHub Action for `layr-cc` and unlimited `cloud.layr.ws` build caches

## [2.0.8](https://github.com/ifdotpy/layr/compare/v2.0.7...v2.0.8) (2026-12-05)

### Features

* **net:** add LBP1 binary `batch-put` / `batch-get` sync protocol in `layr-net` (client + `PeerServer`) with automatic fallback
* **cli:** add native Ed25519 peer request signing to `layr release --public-url`, `layr push --tags` / `--all`, and `layr host start --autoupdate`
* **release:** switch to GitHub `release-please` PR workflow (tag-triggered Studio publisher, no unapproved auto-bumps)

### Performance

* **build:** decouple `layr-cli` crate version from internal workspace crates (`2.0.0`) so release bumps recompile only `layr-cli`

## [2.0.7](https://github.com/ifdotpy/layr/compare/v2.0.6...v2.0.7) (2026-12-05)

### Features

* **cli:** add `layr update` / `layr self-update` with SHA-256 verification and atomic swap
* **release:** add direct HTTP/2 `layr release --public-url [--append]` publishing without layr-v1 or duplicate `.age` uploads

### Performance Improvements

* **release:** set `debug = 0, strip = "symbols"` in release profile, run 3 parallel target dirs, add deterministic signed `Layr.app` content-hash cache, and decouple CLI tarball publish from Apple `.pkg` notarization

## [2.0.0](https://github.com/ifdotpy/layr/releases/tag/v2.0.0) (2026-12-04)

### Features

* **v2:** daemonless SQLite WAL + Git-compatible stacked-layer VCS (`main` + encrypted private layers, zero-copy FUSE3 `io_uring` & macOS 27 FSKit VFS)
* **cache:** first-class content-addressed build caches (`layr cache`, `layr-cc` multicall compiler cache) and atomic warm merges
* **mesh:** symmetric `peer://`, `layr://`, `s3://`, and `git://` remotes with Ed25519 + Bearer auth and `layr run --on <peer>`
* **migration:** built-in `layr migrate-v1` with automatic packing of unpacked v1 Git objects

## [0.66.2](https://github.com/ifdotpy/layr/compare/v0.66.1...v0.66.2) (2026-12-04)


### Bug Fixes

* **try:** probe host toolchain when preparing warm caches for layr try and probes


## [0.66.1](https://github.com/ifdotpy/layr/compare/v0.66.0...v0.66.1) (2026-12-04)


### Bug Fixes

* **packaging:** unregister temporary Layr.app build copies from LaunchServices


## [0.66.0](https://github.com/ifdotpy/layr/compare/v0.65.0...v0.66.0) (2026-12-04)


### Features

* **packaging:** ship layr-cc symlink alongside layr in macOS pkg


### Bug Fixes

* **macos:** bring the layr of install.sh to the version of the pkg


### Performance Improvements

* **status:** skip overlap radar for clean lines on main and compare only changed paths


## [0.65.0](https://github.com/ifdotpy/layr/compare/v0.64.0...v0.65.0) (2026-12-04)


### Features

* **build-cache:** add stateless layr-cc compiler cache with process-group detach and L2/passthrough diagnostics

## [0.64.0](https://github.com/ifdotpy/layr/compare/v0.63.2...v0.64.0) (2026-12-03)


### Features

* **store:** find the stores with layr store list and show all of them in Layr.app


### Bug Fixes

* **gc:** evict the states that a store remote holds


## [0.63.2](https://github.com/ifdotpy/layr/compare/v0.63.1...v0.63.2) (2026-12-03)


### Bug Fixes

* **daemon:** sweep remote caches with the daemon's gateway credentials
* **delete:** delete a line whose cache folder holds output


## [0.63.1](https://github.com/ifdotpy/layr/compare/v0.63.0...v0.63.1) (2026-12-03)


### Bug Fixes

* **macos:** use the daemon's store when Layr.app has no store set

## [0.63.0](https://github.com/ifdotpy/layr/compare/v0.62.2...v0.63.0) (2026-12-02)


### Features

* **cache:** Keep caches warm and correct across merges, links and tool upgrades, with adapter specs as data and one physical copy on disk


## [0.62.2](https://github.com/ifdotpy/layr/compare/v0.62.1...v0.62.2) (2026-12-02)


### Bug Fixes

* **fetch:** never take a freed state as the base of a restore


## [0.62.1](https://github.com/ifdotpy/layr/compare/v0.62.0...v0.62.1) (2026-12-02)


### Bug Fixes

* **s3:** download large S3 objects in retryable 16 MiB range chunks

## [0.62.0](https://github.com/ifdotpy/layr/compare/v0.61.0...v0.62.0) (2026-12-01)


### Features

* **cache-overlays:** support FastCDC diff-pull, fast-line hard links and overlays, and --secret-index

## [0.61.0](https://github.com/ifdotpy/layr/compare/v0.60.3...v0.61.0) (2026-12-01)


### Features

* **macos:** make Layr.app a dashboard of the store


### Bug Fixes

* **overlayfs:** keep the short copy of a file truncated during a save

## [0.60.3](https://github.com/ifdotpy/layr/compare/v0.60.2...v0.60.3) (2026-12-01)


### Performance Improvements

* **change:** read the newest version of every change once in change list --json

## [0.60.2](https://github.com/ifdotpy/layr/compare/v0.60.1...v0.60.2) (2026-12-01)


### Bug Fixes

* **gc:** name a removed cache overlay that still holds states

## [0.60.1](https://github.com/ifdotpy/layr/compare/v0.60.0...v0.60.1) (2026-11-30)


### Bug Fixes

* **wait:** open the read identity before the events of a private project

## [0.60.0](https://github.com/ifdotpy/layr/compare/v0.59.0...v0.60.0) (2026-11-30)


### Features

* **line:** convert a classic line to a fast line

## [0.59.0](https://github.com/ifdotpy/layr/compare/v0.58.4...v0.59.0) (2026-11-30)


### Features

* **cache:** push cold caches from the object store and bound local cache storage

## [0.58.4](https://github.com/ifdotpy/layr/compare/v0.58.3...v0.58.4) (2026-11-29)


### Bug Fixes

* **cache:** build trees from the object store as clones of hot blobs
* **overlay:** let a key manager create a removed cache name again

## [0.58.3](https://github.com/ifdotpy/layr/compare/v0.58.2...v0.58.3) (2026-11-29)


### Bug Fixes

* **remote:** show an untrusted machine as untrusted in remote list
* **pkg:** give Layr.app the layr version

## [0.58.2](https://github.com/ifdotpy/layr/compare/v0.58.1...v0.58.2) (2026-11-29)


### Bug Fixes

* **try:** Start a try check, a merge check and a probe with the warm caches of the state or view

## [0.58.1](https://github.com/ifdotpy/layr/compare/v0.58.0...v0.58.1) (2026-11-28)


### Bug Fixes

* **git:** Give the packs of the git blob folder their real checksum

## [0.58.0](https://github.com/ifdotpy/layr/compare/v0.57.6...v0.58.0) (2026-11-28)


### Features

* **git:** name origin in .git/config; add save -A and left_out in save --json

## [0.57.6](https://github.com/ifdotpy/layr/compare/v0.57.5...v0.57.6) (2026-11-28)


### Bug Fixes

* **remote:** carry only the kept caches that are here in a key change, and keep the overlay keys

## [0.57.5](https://github.com/ifdotpy/layr/compare/v0.57.4...v0.57.5) (2026-11-28)


### Bug Fixes

* **ls-files:** List the files of the state or view in a copy of layr try

## [0.57.4](https://github.com/ifdotpy/layr/compare/v0.57.3...v0.57.4) (2026-11-28)


### Performance Improvements

* **remote:** read only the new epoch log segments, and list a large pack folder in parts

## [0.57.3](https://github.com/ifdotpy/layr/compare/v0.57.2...v0.57.3) (2026-11-28)


### Bug Fixes

* **remote:** Name the gateway's reason in a refused request

## [0.57.2](https://github.com/ifdotpy/layr/compare/v0.57.1...v0.57.2) (2026-11-28)


### Bug Fixes

* **follow:** pass when a folder cache overlay is not on this machine

## [0.57.1](https://github.com/ifdotpy/layr/compare/v0.57.0...v0.57.1) (2026-11-27)


### Bug Fixes

* **git:** Free the shadow of a fast line before waiting for the line

## [0.57.0](https://github.com/ifdotpy/layr/compare/v0.56.4...v0.57.0) (2026-11-27)


### Features

* **git:** Copy the git blobs into the git store when their folder does not mount

## [0.56.4](https://github.com/ifdotpy/layr/compare/v0.56.3...v0.56.4) (2026-11-27)


### Performance Improvements

* **fs-unix:** Reuse the resolved parent in DirectoryTree lookups and observe btrfs hints by stat only
* **core:** Read the store marker, object store and model once per command

## [0.56.3](https://github.com/ifdotpy/layr/compare/v0.56.2...v0.56.3) (2026-11-27)


### Performance Improvements

* **storage:** Batch initial object durability and avoid redundant syncs

## [0.56.2](https://github.com/ifdotpy/layr/compare/v0.56.1...v0.56.2) (2026-11-27)


### Performance Improvements

* **status:** Join the status cache with one merge pass and store its entries compactly

## [0.56.1](https://github.com/ifdotpy/layr/compare/v0.56.0...v0.56.1) (2026-11-26)


### Performance Improvements

* **layrfs:** Reuse searchers in indexed rg

## [0.56.0](https://github.com/ifdotpy/layr/compare/v0.55.2...v0.56.0) (2026-11-26)


### Features

* **queue:** name a pending entry without an approval of its state in queue list


### Bug Fixes

* **cli:** Reject ignored options and keep objects stat read-only
* **push:** a failed cache overlay push no longer fails the push
* **remote:** renew a reused read proof after the gateway's 404 "no such project"
* **tests:** settle two racy tests; say that --name limits a trust
* **remote:** take the gateway routes when the Cloud server reader refuses access epochs
* **remote:** read Git packs of earlier key epochs after a rotation


### Performance Improvements

* **free:** Skip native retirement when markers prove there is nothing to do
* **fs:** Reflink a shrinking replacement after truncation
* **linux:** Use mimalloc with lazy commit on x86_64 musl
* **history:** Read only the selected Git file in mixed history
* **remote:** check the key epoch against the record logs once

## [0.55.2](https://github.com/ifdotpy/layr/compare/v0.55.1...v0.55.2) (2026-11-23)


### Bug Fixes

* **layrfs:** read the entitlements of the extension before testing them

## [0.55.1](https://github.com/ifdotpy/layr/compare/v0.55.0...v0.55.1) (2026-11-23)


### Bug Fixes

* **gitpack:** End the macOS pack server when its project is gone

## [0.55.0](https://github.com/ifdotpy/layr/compare/v0.54.2...v0.55.0) (2026-11-23)


### Features

* **macos:** name the LayrFS app Layr.app

## [0.54.2](https://github.com/ifdotpy/layr/compare/v0.54.1...v0.54.2) (2026-11-23)


### Bug Fixes

* **remote:** Honor wait and scoped check retry deadlines

## [0.54.1](https://github.com/ifdotpy/layr/compare/v0.54.0...v0.54.1) (2026-11-23)


### Performance Improvements

* **status:** Reuse the saved live compare of an unchanged folder

## [0.54.0](https://github.com/ifdotpy/layr/compare/v0.53.0...v0.54.0) (2026-11-23)


### Features

* **pkg:** package a given release build of layr (LAYR_BIN)


### Bug Fixes

* **checks:** Run the seed command of the project on each new main in the scoped watcher
* **init:** Let the first migration run while the user daemon serves the store


### Performance Improvements

* **save:** Check the later cache walks of a line delete against the first walk's map
* **history:** Share one object store per history command and compare only selected paths

## [0.53.0](https://github.com/ifdotpy/layr/compare/v0.52.0...v0.53.0) (2026-11-23)


### Features

* **remote:** Add layr wait, and run the scoped checks on a signal


### Bug Fixes

* **layrfs:** Read the signature of the app before testing it
* **layrfs:** A tool server in another mount namespace leaves the tool to the real one


### Performance Improvements

* **checks:** Run one macOS test per core, the longest first

## [0.52.0](https://github.com/ifdotpy/layr/compare/v0.51.7...v0.52.0) (2026-11-22)


### Features

* **git:** keep the files of the git history once, in the object store


### Bug Fixes

* **layrfs:** keep the far patch tests below the file size limit of a check
* **git:** keep the index of a first export again, and test migrate on snapshot storage

## [0.51.7](https://github.com/ifdotpy/layr/compare/v0.51.6...v0.51.7) (2026-11-22)


### Performance Improvements

* **push:** List only the state shards of the tips and the records folder once

## [0.51.6](https://github.com/ifdotpy/layr/compare/v0.51.5...v0.51.6) (2026-11-22)


### Performance Improvements

* **store:** Check fresh state IDs with a set when importing records

## [0.51.5](https://github.com/ifdotpy/layr/compare/v0.51.4...v0.51.5) (2026-11-22)


### Performance Improvements

* **status:** Read each overlay, state tree and recent automatic state once when planning overlaps

## [0.51.4](https://github.com/ifdotpy/layr/compare/v0.51.3...v0.51.4) (2026-11-22)


### Performance Improvements

* **store:** Select push candidates from one catalog read and one object store open

## [0.51.3](https://github.com/ifdotpy/layr/compare/v0.51.2...v0.51.3) (2026-11-21)


### Bug Fixes

* **status:** Honor --no-renames and print porcelain for a bare -z
* Raise the soft open files limit at start
* **overlayfs:** Retry a busy unmount for up to 2 s
* **remote:** Allow clock skew in the gateway session challenge


### Performance Improvements

* **merge:** Scan for conflict markers in bytes and stop at the first pair
* **status:** Group untracked folders by path ancestors in status and ls-files
* **save:** Skip redundant named cache comparisons

## [0.51.2](https://github.com/ifdotpy/layr/compare/v0.51.1...v0.51.2) (2026-11-21)


### Bug Fixes

* **objects:** Sync store writes and keep working past damaged objects and state records
* **fs:** Preserve file length when saves shrink at block boundaries


### Performance Improvements

* **remote:** Report gateway transfers and batch Git manifests
* **blame:** Read imported history through one batched Git reader

## [0.51.1](https://github.com/ifdotpy/layr/compare/v0.51.0...v0.51.1) (2026-11-21)


### Bug Fixes

* **status:** Bind cached comparisons to selected overlay layers


### Performance Improvements

* **save:** Compare only the paths that add staged in a named save

## [0.51.0](https://github.com/ifdotpy/layr/compare/v0.50.0...v0.51.0) (2026-11-21)


### Performance Improvements

* **push:** Skip idle cache sweeps and slots that exist
* **fetch:** Filter overlay discovery before reading remote keys
* **save:** Reuse checked comparisons and avoid duplicate warnings
* **fetch:** Batch local history and presence checks
* **commands:** Avoid inherited cleanup and repeated path reads
* **changes:** Consume rename candidates in content queues
* **add:** Compare only the named paths, before the project lock, on Linux too
* **status:** Combine renames in overlap compares instead of comparing the folder again


### Bug Fixes

* **objects:** Check out native states through export
* **cache:** Initialize empty regenerable folders as cold output
* **save:** Save a line when a build-output overlay is not on this machine
* **ids:** Draw temporary names from the OS after the service forks

## [0.50.0](https://github.com/ifdotpy/layr/compare/v0.49.0...v0.50.0) (2026-11-19)


### Features

* **cache:** Caches are portable by default
* **queue:** Fail the waiting entries that conflict with a new head


### Performance Improvements

* **remote:** Pipeline fetch, clone and push on one bounded transfer pool
* **remote:** Batch and parallelize object reads through every backend wrapper
* **remote:** Negotiate HTTP/2 for gateway and CDN requests
* **remote:** Reuse checked record segments when hydrating push parents
* **fetch:** Revalidate object listings with a conditional request
* **status:** Read the overlays of the project once for all compared lines
* **log:** Filter paths before comparing history content


### Bug Fixes

* **checks:** Give caches back from a passing check of a queue candidate
* **fs:** Stop a sparse copy when the source shrinks under SEEK_HOLE, and make the fs stack pass the Linux and APFS checks
* **save:** Prepare automatic and final states before publication
* **remote:** Discover overlay keys without listing cache objects, skip an overlay key whose creator record has not arrived, and keep the storage of a clone's source
* **clone:** Keep history lazy and recognize fallback Git HEAD
* **add:** Stage removals before additions on a case-insensitive volume
* **views:** A virtual line shown as a folder gets new cache provenance


### Code Refactoring

* **sync:** Separate local replica access from remote transport behind traits

## [0.49.0](https://github.com/ifdotpy/layr/compare/v0.48.0...v0.49.0) (2026-11-16)


### ⚠ BREAKING CHANGES

* **build:** Rust 1.100 builds layr

### Features

* **cache:** Caches are portable by default; `cache-location-bound` (or `cache.location-bound`) keeps a folder's output at its build location
* **fs:** Add plain-directory and in-memory backends for tests
* **lines:** Delete a line by id atomically
* **queue:** Enforce the expected target head when the queue merges
* **store:** `init --objects` and `git clone --objects` create a project in object store v2; new projects stay on v1 by default


### Performance Improvements

* **diff:** Reuse metadata and prune unchanged object trees, and use filesystem change hints
* **git:** Stream initial exports directly into a pack, without repeated materialization
* **objects:** Keep incremental saves after native retirement, and reuse scratch buffers for file hashing
* **overlayfs:** Preserve owner-normalized layers for new lines, and speed up candidate enumeration
* **repo:** Reuse validated comparisons across save and merge
* **service:** Resolve caller groups once per request
* **status:** Share the validated status cache on every platform


### Bug Fixes

* **deps:** Resolve cargo-deny advisories and license findings
* **init:** Ask git once for the changed paths of the checkout, with no pathspec
* **objects:** Ignore the times of nested subvolume placeholders, and match v1 merge and log behaviour on object-backed projects
* **overlays:** Keep cache build output out of the base object store
* **service:** Prune and repack object stores periodically
* **fs:** Keep export, sync, project copy, history and privileged checks working when the temporary folder is not on the store's filesystem
* **apfs:** Remove sealed entries and links while a thin state is made complete, and treat a file that shrinks during a compare as changed
* **merge:** Revalidate the prepared comparison, and keep the overlay working content as an automatic state
* **save:** Refuse a save after a git command moved `.git/HEAD`, before reporting nothing to save
* **gc:** An overlay that cannot open no longer fails object maintenance
* **init:** States from `init --from` belong to the service again; the line belongs to its owner
* **lines:** A line delete destroys the `.git` subvolume first, with no search


### Code Refactoring

* **fs:** Move the APFS, OverlayFS and btrfs backends behind one filesystem core trait, and remove the legacy facades
* **store:** Typed project and line locks, catalog transactions and commit outcomes
* **model:** Typed line transitions, conflict subjects and record verification states

## [0.48.0](https://github.com/ifdotpy/layr/compare/v0.47.0...v0.48.0) (2026-11-16)


### Features

* **checks:** Run one check of several states at once with checks run --slot
* **checks:** Add a scoped check watcher for laptop runners
* **queue:** Take a titled entry as merged when a merge train landed its squash


### Performance Improvements

* **fetch:** List the overlay keys per folder, not every overlay object
* **migrate:** Verify a state built from Git against its commit instead of a checkout
* **migrate:** Verify states on parallel threads and journal them in import order
* **migrate:** Trace the phases of import and verify, and flush each progress line
* **objects:** Keep the native copy of each line head on Linux for the next incremental write


### Bug Fixes

* **caches:** A freed cache state no longer stops line new
* **checks:** A root revoke takes back the check results of every user of the machine
* **checks:** Build warm and stop the macOS cleanup hang on FIFOs
* **ci:** Make check locking and copy assertions deterministic
* **cli:** Show save --overlays [--folder] and fsck --overlays in the help
* **fetch:** Never wait for the parent project's lock while an overlay is locked
* **follow:** Give the daemon's follow pass the gateway credentials of the daemon
* **gc:** Keep the state of a pending queue entry
* **line:** Delete a line that a process uses on OverlayFS
* **merge:** A merge into a protected line refuses conflicts before recording anything
* **merge:** Free the caches of a line when its work is merged
* **migrate:** Delete each verification checkout at once instead of through the trash
* **migrate:** Read LAYR_MIGRATE_MIN_FREE_GIB from the command environment

## [0.47.0](https://github.com/ifdotpy/layr/compare/v0.46.0...v0.47.0) (2026-11-13)


### Features

* **checks:** checks run --only starts the named checks, in parallel with other --only runs

## [0.46.0](https://github.com/ifdotpy/layr/compare/v0.45.0...v0.46.0) (2026-11-13)


### Features

* **gc:** evict cache states that a store remote holds
* **json:** Describe the new change, review and line-name fields and add a save schema ([ffa54a6](https://github.com/ifdotpy/layr/commit/ffa54a67c5ad68d5b859cd01874da67b7271b2ac))


### Bug Fixes

* **cli:** Show the help of store, store-version and schema, and keep text values of --title, --description and --reason ([3ba09c8](https://github.com/ifdotpy/layr/commit/3ba09c800a86864351ee23ca37a6172740df8944))
* **fetch:** Check that a store remote holds a missing cache, fetch caches on merge and adopt, and do not wait for a failed remote
* **fetch:** Take no cache data on a plain fetch or clone, and fetch caches on demand
* **gc:** Read the published key epoch and keep other machines' caches on a key change
* **gc:** Count a cache copy only in the store's current key epoch
* **gc:** Skip an overlay that has no project on this machine
* **git:** Accept a line's .git HEAD at any commit that layr maps to its head
* **line:** Refuse a rename to a folder that another line keeps, and give no folder to a line whose folder another line keeps ([496e0a7](https://github.com/ifdotpy/layr/commit/496e0a7f8fd59ff5c0ebf9f482e1975750cec7e0))
* **line:** Refuse to delete a line with unsaved changes unless --discard ([b72e670](https://github.com/ifdotpy/layr/commit/b72e6708bdd123a7f7bbe91cf284f688c79beb9a))
* **model:** Build the read model only from records that take effect ([76c985a](https://github.com/ifdotpy/layr/commit/76c985ac91dc0d396cd7e1d98e373d79afd30851))
* **review:** Accept unknown fields of review payloads and read each payload only in its own op ([2db232a](https://github.com/ifdotpy/layr/commit/2db232a60d2b6a978414c16c479e8a2ce0eca6fb))
* **service:** Periodic saves and the free step no longer wait for the project lock
* **undo:** Skip change records and comments so undo finds the last undoable operation ([f568371](https://github.com/ifdotpy/layr/commit/f568371e5d5e45f747f61de08b07972ccb660eb5))
* **work:** Allow restore, clean and reset to the head in a protected line ([2d18c54](https://github.com/ifdotpy/layr/commit/2d18c543af46c0b66e4d600d7eab1ebfcf7920f3))

## [0.45.0](https://github.com/ifdotpy/layr/compare/v0.44.0...v0.45.0) (2026-11-13)


### Features

* **clone:** --overlay takes only the named layers, as for a fetch


### Bug Fixes

* **checks:** The default process limit of a check is 4096 on Linux too
* **checks:** Bound the memory of a check with RLIMIT_DATA, not RLIMIT_AS
* **remote:** Any refused batch read falls back to single reads
* **remote:** A refused delete stops the cache sweep with a warning, not the push
* **retest:** Save the record and cache folders with save --overlays --folder


### Performance

* **remote:** Read record segments in batches of 256 through a gateway

## [0.44.0](https://github.com/ifdotpy/layr/compare/v0.43.0...v0.44.0) (2026-11-12)


### ⚠ BREAKING CHANGES

* **overlay:** A line is the same line on every overlay: the store of an overlay holds each line with its own id and name. New overlays have follow mode only (`overlay create --mode shared` exits 2). Run `layr overlay migrate-parts` once per project to move a store of an older layr (old stacks, `line-<id>` names, the `cache` flag).
* **cli:** No flag names caches. `save --caches`, `merge --caches-only` and `fsck --caches` are `save --overlays`, `merge --overlays-only` and `fsck --overlays`. `--caches`, `--no-caches` and `--caches-of` on push, fetch, pull, sync and clone are removed. Each old flag exits with status 2 and names its replacement.

### Features

* **fetch:** `fetch --line <name> --overlay <layer>` takes the history of the chosen lines on the chosen layers only (`base` is the base); `--heads` takes their heads. `push` takes the same flags.
* **overlay:** A state records its part on each overlay (`parts`); `line new`, `reset --hard`, merges and `view <state>` use them. A hidden overlay records its parts in its own records.
* **overlay:** The view of a line folder holds its overlays (`overlay use`, `overlay order`, `view --overlay`, `view --folder`).
* **overlay:** A cache is an ordinary overlay with properties: build output of each platform is its own overlay (`target.<os>-<arch>`), and `platform`, `trust`, `history` and `folder` decide how it behaves.
* **objects:** Parts of folder overlays are stored as v2 objects in the overlay's own object store; gc prunes each object store.
* **free:** free dead temporary copies, trash, leaked states and Git-built trees on time; migrate --delete-old fixes ([5283263](https://github.com/ifdotpy/layr/commit/528326305dfe326eff4a3ca3fac463cfba12fdbb))


### Bug Fixes

* **remote:** A push sends states that are here only as objects; a line whose head is not on the remote yet is named on stderr and fails only a fetch that names it.
* **overlay:** A hidden overlay adds no record to the project; a state that changes only overlays keeps a stable git commit; a merge brings an overlay only with a change.
* **free:** a dry run and fsck leave temporary copies of dead processes in place ([a6fca89](https://github.com/ifdotpy/layr/commit/a6fca8983aa627e3e6bbdb9d529ee96683c2268b))
* **queue:** a required check that failed on another platform fails the queue entry with the reason instead of keeping it pending ([3c8aa74](https://github.com/ifdotpy/layr/commit/3c8aa747de5daca6355e0e6d3a24b00e86f3025f))
* **status:** Ignore com.apple.provenance when a file is written again ([b86435e](https://github.com/ifdotpy/layr/commit/b86435e01524c1f32d081dd043b2ef6e72b79b6e))


### Performance

* **remote:** Object reads through a gateway come from its CDN (`x-layr-cdn: 1`, with a fallback through the gateway); fetch, push, `release files`, `release verify-main` and the follow pass read each record segment once; `checks pending` reads the newest change versions in one query.
* **remote:** Every gateway client uses `LAYR_GATEWAY_CA_FILE` of the process.

## [0.43.0](https://github.com/ifdotpy/layr/compare/v0.42.0...v0.43.0) (2026-11-11)


### Features

* **free:** free dead temporary copies, trash, leaked states and Git-built trees on time; migrate --delete-old fixes

## [0.42.0](https://github.com/ifdotpy/layr/compare/v0.41.2...v0.42.0) (2026-11-11)


### Features

* **migrate:** allow explicit exceptions for unavailable states
* **store:** Integrate object store v2, LayrFS and virtual Git


### Bug Fixes

* **checks:** an older head's check keeps a newer head's caches; checks of states without rust-toolchain.toml use the prepared Rust
* **checks:** keep the macOS check skips and skip the gateway fixture test without its fixture
* **checks:** the macOS check skips the loopback TCP tests of api_tests and runner, which the Linux unit check runs
* **migrate:** a state imported from Git may differ only in file times, which each Git build sets anew
* **cache:** the cargo listing copy calls /bin/cp on macOS, not a GNU cp from PATH
* **migrate:** a state in the free queue without an owner counts as freed
* **migrate:** free the trees that Git built every 100 states, so a run over Git history does not fill the disk
* **migrate:** preserve absent unowned records after replay

## [0.41.2](https://github.com/ifdotpy/layr/compare/v0.41.1...v0.41.2) (2026-11-10)


### Bug Fixes

* **caches:** `clone` and `fetch --caches-of <line>` take the newest cache of this platform saved with a head: a newer cache of another platform (an x86 check runner's after an arm one's) no longer leaves the line cold
* **gc:** `gc --repair` also removes the temporary folders that a killed process left in the work folder of a cache overlay (a whole copy of `target` each); before, only the project's own were removed

## [0.41.1](https://github.com/ifdotpy/layr/compare/v0.41.0...v0.41.1) (2026-11-09)


### Bug Fixes

* **checks:** a passing check of a pending fast-forward queue entry into a protected line gives its caches back as that line's next head, so main stays warm when a server queue (Layr Cloud) merges it
* **caches:** `clone` and `fetch --caches-of <line>` take the cache saved with every machine's head of the line, so a runner whose own main is older still starts warm

## [0.41.0](https://github.com/ifdotpy/layr/compare/v0.40.1...v0.41.0) (2026-11-09)


### Features

* **checkpoints:** `save --keep <name>` keeps a state on this machine through retention, reindex and undo; `keep list` and `keep drop` manage them; `diff -z --exclude-standard` and `restore --clean` give tools git-compatible checkpoint diffs and restores
* **checks:** checks run in a working sandbox on Linux and macOS (private Unix sockets, system users, gateway fixtures), privileged checks see their copy at /work as sandboxed checks do, and a root check's temporary folder is a Btrfs in memory
* **access:** admin.machines gives other machines the creator's rights ([dae710e](https://github.com/ifdotpy/layr/commit/dae710ead16fa1a86590bd5ccf588e5bd2ffd2e4))


### Bug Fixes

* **checks:** the privileged checks pass as root: short TMPDIR, derive opt-in in a test ([b6bc9ef](https://github.com/ifdotpy/layr/commit/b6bc9efdeeb4bfa4f37ae96aa19957e99fdcee87))
* **diff:** an unknown revision is an error, as in git ([9cedcd7](https://github.com/ifdotpy/layr/commit/9cedcd7619efdaa118c635c1806a555fbd194c54))


### Performance

* **git:** a save in a Git-store line no longer walks every earlier unpushed save ([971068e](https://github.com/ifdotpy/layr/commit/971068e4757fa28976e048241704380006871b5c))

## [0.40.1](https://github.com/ifdotpy/layr/compare/v0.40.0...v0.40.1) (2026-11-07)


### Bug Fixes

* **release:** layr and layr-api share the workspace version; store-version types its daemon field ([#424](https://github.com/ifdotpy/layr/issues/424)) ([20095de](https://github.com/ifdotpy/layr/commit/20095de273fa3a415afd9e968cd99fb6840b8ec2))


### Performance

* **apfs:** fast-forward merge and line new without whole-tree copies ([#417](https://github.com/ifdotpy/layr/issues/417)) ([526d97e](https://github.com/ifdotpy/layr/commit/526d97ed07f12b75d3da7b7c616d4ac8cc54bbc5))

## [0.40.0](https://github.com/ifdotpy/layr/compare/v0.39.1...v0.40.0) (2026-11-07)


### Features

* **queue:** a queued merge that waits for its checks keeps its candidate for the next pass ([#421](https://github.com/ifdotpy/layr/issues/421)) ([1a4da4d](https://github.com/ifdotpy/layr/commit/1a4da4d992e78dc4fe54d491ff0f8f760e11f901))


### Bug Fixes

* **caches:** a cache hook worker stops with its processes when the layr process that started it goes ([#419](https://github.com/ifdotpy/layr/issues/419)) ([32ca462](https://github.com/ifdotpy/layr/commit/32ca462389d2023bd4c23ef9127aa593def56d10))

## [0.39.1](https://github.com/ifdotpy/layr/compare/v0.39.0...v0.39.1) (2026-11-07)


### Bug Fixes

* **caches:** a command stopped at its limit takes its child processes with it; the warm limit is 2 h ([#416](https://github.com/ifdotpy/layr/issues/416)) ([6d01b59](https://github.com/ifdotpy/layr/commit/6d01b592b97e15a34c6c00ab38b97fe6499ac1ed))

## [0.39.0](https://github.com/ifdotpy/layr/compare/v0.38.1...v0.39.0) (2026-11-07)


### Features

* **remote:** Private and Public store modes keep plain objects without keys ([#395](https://github.com/ifdotpy/layr/issues/395)) ([32580f1](https://github.com/ifdotpy/layr/commit/32580f101ebd62831bcf2fc9b6a8366cb3e5f730))


### Bug Fixes

* **caches:** the copy of a node prune lives outside the work tree; store-version names the layr version ([#411](https://github.com/ifdotpy/layr/issues/411)) ([eb31df9](https://github.com/ifdotpy/layr/commit/eb31df94c552aa34eb1f5fe6837799f2a77846fd))
* **caches:** a union of two caches takes each cargo unit whole from one side ([#408](https://github.com/ifdotpy/layr/issues/408)) ([106b071](https://github.com/ifdotpy/layr/commit/106b071a9b9d6472fc829add95f5683242803d77))
* **caches:** a node prune, warm or recovery removes node_modules.layr-broken left by an interrupted restore ([#407](https://github.com/ifdotpy/layr/issues/407)) ([a677418](https://github.com/ifdotpy/layr/commit/a6774185ad57dad4a1b7c362b0aa8f9f39c6fee4))
* **checks:** a line that checks.lines names after its delete is skipped, not fatal ([#412](https://github.com/ifdotpy/layr/issues/412)) ([e36eb06](https://github.com/ifdotpy/layr/commit/e36eb066820cfbdce7d15ef3f6aabdcd243375b8))
* **remote:** hash every visited file on push instead of trusting size and mtime ([f6b0c0c](https://github.com/ifdotpy/layr/commit/f6b0c0c67e7529b382db506fa69faf22f3d31d24))
* **remote:** end the heads index publish loop through its condition ([0d03dc8](https://github.com/ifdotpy/layr/commit/0d03dc8674e3a7df129ae6267280cc7b182ca7bf))


### Performance

* **cli:** one epilogue database connection and fewer request allocations ([44b1d42](https://github.com/ifdotpy/layr/commit/44b1d42ee9e9fbd9f46db8010e6539979bbc7f11))
* **core:** one allocation per output line and a schema check query built once ([35e8c1a](https://github.com/ifdotpy/layr/commit/35e8c1a9195f0e9c9ea280246b29282bd7320ce6))
* **diff:** batch pin bookkeeping and release diff pins on the open database ([6b5fa95](https://github.com/ifdotpy/layr/commit/6b5fa953f63d6c3cda57c4da1f8c2133edfa1a39))
* **free:** confirm live pin holders with one batched process lookup ([8437920](https://github.com/ifdotpy/layr/commit/8437920ec4adb781668c740e53bfd99d1076e476))
* **history:** select imported changes by path before loading blobs ([69cbedf](https://github.com/ifdotpy/layr/commit/69cbedfc21a026f1e6265a38fc80ec89fd75312f))
* **history:** linear grep, borrowed diff rendering, single-load history walk and shared edit operations ([66234a5](https://github.com/ifdotpy/layr/commit/66234a56f79f3736aaefe8959f3a40fe6e6eb0c6))
* **line:** record a line batch in one transaction and resolve the author once ([b25a660](https://github.com/ifdotpy/layr/commit/b25a660838475eec0da515ce5304b37a5811aff2))
* **merge,git:** compute merge sides once, prepare git export once, stream loose objects ([c4b4311](https://github.com/ifdotpy/layr/commit/c4b431111472ee01de70bcdefc67d5d81c103956))
* **overlay:** open each overlay project once per read helper ([e261cf2](https://github.com/ifdotpy/layr/commit/e261cf29a9aaa65e8d0e72dacbadd314c113bfe3))
* **overlay:** open each overlay project once per listing ([a0ae614](https://github.com/ifdotpy/layr/commit/a0ae614223866465a1b9d6379dc5b0e24fb56d9d))
* **radar:** write rebuildable overlap caches without fsync ([85cb425](https://github.com/ifdotpy/layr/commit/85cb4259e39731c4234a852a57efe2a2ae5bd082))
* **radar:** skip overlap compares when the base is the head or the states match ([05760b1](https://github.com/ifdotpy/layr/commit/05760b1407415601d242d5191da760408c830f55))

## [0.38.1](https://github.com/ifdotpy/layr/compare/v0.38.0...v0.38.1) (2026-11-06)


### Bug Fixes

* **remote:** renew the gateway read proof before expiry and on 401 ([#403](https://github.com/ifdotpy/layr/issues/403)) ([01f4e56](https://github.com/ifdotpy/layr/commit/01f4e5658fb2d3663466fd4c279a567a05c22330))

## [0.38.0](https://github.com/ifdotpy/layr/compare/v0.37.0...v0.38.0) (2026-11-06)


### ⚠ BREAKING CHANGES

* cut compatibility shims ([#372](https://github.com/ifdotpy/layr/issues/372))
* **caches:** caches live in cache overlays only; old cache snapshots of states go ([#389](https://github.com/ifdotpy/layr/issues/389))
* **merge:** remove the options that did nothing; pick --continue says what to do ([#380](https://github.com/ifdotpy/layr/issues/380))
* **park:** park keeps the changes as a line without a folder ([#375](https://github.com/ifdotpy/layr/issues/375))
* **remote:** push roles: remote.&lt;name&gt;.push required|optional|off ([#374](https://github.com/ifdotpy/layr/issues/374))

### Features

* **api:** Add typed store-version command contract ([#364](https://github.com/ifdotpy/layr/issues/364)) ([fe65fbc](https://github.com/ifdotpy/layr/commit/fe65fbc6e7ef450fd2d55088563fe7a3e2e65fa0))
* **caches:** caches live in cache overlays only; old cache snapshots of states go ([#389](https://github.com/ifdotpy/layr/issues/389)) ([45d9039](https://github.com/ifdotpy/layr/commit/45d9039326926a038b1554e6402790b3e39cd52a))
* **daemon:** store-version reports the daemon build; follow warns on another build ([#377](https://github.com/ifdotpy/layr/issues/377)) ([41834d9](https://github.com/ifdotpy/layr/commit/41834d9e0e901c40bbb6af9de6d4903585072834))
* **park:** park keeps the changes as a line without a folder ([#375](https://github.com/ifdotpy/layr/issues/375)) ([ea5514d](https://github.com/ifdotpy/layr/commit/ea5514de360d3cf138b9fe2a7ce295e374b8ff83))
* **queue:** a queue entry with a conventional title lands as one state with that title ([#397](https://github.com/ifdotpy/layr/issues/397)) ([1187fb5](https://github.com/ifdotpy/layr/commit/1187fb5d46a0b91879439b1040fbcff2152d095a))
* **release:** layr release prepare writes the next version and its changelog as release-please did ([#394](https://github.com/ifdotpy/layr/issues/394)) ([6b03a0c](https://github.com/ifdotpy/layr/commit/6b03a0cff717dcfaf57d650b9c2f1578ebc5e325))
* **remote:** push roles: remote.&lt;name&gt;.push required|optional|off ([#374](https://github.com/ifdotpy/layr/issues/374)) ([3240b75](https://github.com/ifdotpy/layr/commit/3240b759fa188d63b32ba664424824f70bd9f960))
* **usage:** count the commands that run on this machine ([#376](https://github.com/ifdotpy/layr/issues/376)) ([fb1b888](https://github.com/ifdotpy/layr/commit/fb1b888c0dec38981da8c225452224bda2e679ca))


### Bug Fixes

* **attest:** root revokes the attestations of every user of its machine ([#386](https://github.com/ifdotpy/layr/issues/386)) ([e0fa6fd](https://github.com/ifdotpy/layr/commit/e0fa6fdbdf8c39d6fd69b833194fe6cfdaccf9b8))
* **caches:** a stopped node prune never puts a partial copy back; a damaged folder is repaired before its mark goes ([#391](https://github.com/ifdotpy/layr/issues/391)) ([1234fde](https://github.com/ifdotpy/layr/commit/1234fdeeb64bf354cdee687cfd8169a092169002))
* **caches:** a cargo warm build runs every sweep command when one fails ([#388](https://github.com/ifdotpy/layr/issues/388)) ([5cffd30](https://github.com/ifdotpy/layr/commit/5cffd307f176ca5dfb3723601bb10259b91ef701))
* **caches:** copy node_modules with the system cp on macOS ([#383](https://github.com/ifdotpy/layr/issues/383)) ([d270f98](https://github.com/ifdotpy/layr/commit/d270f98c9eb581f0afd028c2087056d122a7508e))
* **checks:** a check job that waits on this machine says why ([#385](https://github.com/ifdotpy/layr/issues/385)) ([7636e93](https://github.com/ifdotpy/layr/commit/7636e9314b3356494e4f5b36324a7b656533949d))
* **checks:** checks.changes plans the newest version of each open change, newest states first ([#371](https://github.com/ifdotpy/layr/issues/371)) ([eb79dcf](https://github.com/ifdotpy/layr/commit/eb79dcfa78cdcb686da68d2427d69b99f6ddc3ee))
* **checks:** a save-back records the source times of the check copy ([#379](https://github.com/ifdotpy/layr/issues/379)) ([f45359e](https://github.com/ifdotpy/layr/commit/f45359eef502ac6cccdf9a433908a276fd52e623))
* **db:** a temporary SQLite lock (SQLITE_PROTOCOL, SQLITE_BUSY) is retried instead of failing the command ([#401](https://github.com/ifdotpy/layr/issues/401)) ([8b14acc](https://github.com/ifdotpy/layr/commit/8b14accf742b9bb8c0305b499c506af324f97bbc))
* **gc:** reserve a tree before eviction removes it, so a reader cannot pin it meanwhile ([#378](https://github.com/ifdotpy/layr/issues/378)) ([f418d0c](https://github.com/ifdotpy/layr/commit/f418d0c6191122792057c4d16aad3560c337ee9b))
* **merge:** remove the options that did nothing; pick --continue says what to do ([#380](https://github.com/ifdotpy/layr/issues/380)) ([59ecc34](https://github.com/ifdotpy/layr/commit/59ecc34ac9e52a32798444ceca950f406b8d32ac))
* **remote:** a store push leaves out a state that a free step queued ([#400](https://github.com/ifdotpy/layr/issues/400)) ([a027735](https://github.com/ifdotpy/layr/commit/a027735531a3bcbb190ef553b88b98e5106f8e1d))
* **remote:** a cache sweep leaves a remote tree that cannot be decoded; main builds again ([#399](https://github.com/ifdotpy/layr/issues/399)) ([7ce9845](https://github.com/ifdotpy/layr/commit/7ce9845cf5be34a750f0391f386abb48850c91df))
* **remote:** a push takes a remote base tree that cannot be read as absent ([#398](https://github.com/ifdotpy/layr/issues/398)) ([be9917a](https://github.com/ifdotpy/layr/commit/be9917a5007db41b12f2d6c242cf7c5907540cdb))
* **remote:** a cache overlay push holds the overlay's project lock only for its key records ([#392](https://github.com/ifdotpy/layr/issues/392)) ([3c39de3](https://github.com/ifdotpy/layr/commit/3c39de388417827df1c3aace244610c91fbaebb9))
* **service:** the macOS user daemon applies person requests and runs the queue on its tick ([#373](https://github.com/ifdotpy/layr/issues/373)) ([d3a7650](https://github.com/ifdotpy/layr/commit/d3a7650c78c56b1983d265e019cd7a3952ae5f28))
* **store:** the root snapshot check covers the volumes of the store ([#381](https://github.com/ifdotpy/layr/issues/381)) ([c10f796](https://github.com/ifdotpy/layr/commit/c10f796d4ac7bddcf4adbf2ad114ead2bdc8c71a))


### Performance

* **oplog:** Limit indexed records before decoding ([#241](https://github.com/ifdotpy/layr/issues/241)) ([adb4a7c](https://github.com/ifdotpy/layr/commit/adb4a7c2c6110be40102ce3a415ed61c67482f77))
* **remote:** a store push checks its tips 32 at a time ([#387](https://github.com/ifdotpy/layr/issues/387)) ([bc565a5](https://github.com/ifdotpy/layr/commit/bc565a59e1f78dfd074b9a01c13e2501c2a99fe5))


### Code Refactoring

* cut compatibility shims ([#372](https://github.com/ifdotpy/layr/issues/372)) ([2f88053](https://github.com/ifdotpy/layr/commit/2f8805376695d19c965db7aa7e43d72abe528f0f))

## [0.37.0](https://github.com/ifdotpy/layr/compare/v0.36.0...v0.37.0) (2026-11-06)


### ⚠ BREAKING CHANGES

* **remote:** remove the Desk v1 import ([#357](https://github.com/ifdotpy/layr/issues/357))

### Features

* **review:** path owners and approvals that a change of some paths keeps ([#353](https://github.com/ifdotpy/layr/issues/353)) ([4b04e33](https://github.com/ifdotpy/layr/commit/4b04e33eb68ce45c0bf75a17503e73676ffbc320))
* **status:** Add overlap and ignored output opt-outs ([#366](https://github.com/ifdotpy/layr/issues/366)) ([1c411d9](https://github.com/ifdotpy/layr/commit/1c411d9b1486fcb4ddf30a3bdf9287cc2d86e1d8))


### Bug Fixes

* **caches:** a node cache prune or warm step leaves package-lock.json and package.json of the line as they were ([#356](https://github.com/ifdotpy/layr/issues/356)) ([652ed0a](https://github.com/ifdotpy/layr/commit/652ed0a4224e2af6403a86f7fffe31a8ee45e67d))
* **caches:** relocate also reads the binary dep-info of a unit ([#347](https://github.com/ifdotpy/layr/issues/347)) ([4e464b8](https://github.com/ifdotpy/layr/commit/4e464b8f53b44bcd96fd61fbc1577c33a8dcea73))
* **deps:** update zstd-safe for RUSTSEC-2026-0398 and RUSTSEC-2026-0403 ([#367](https://github.com/ifdotpy/layr/issues/367)) ([2cb1656](https://github.com/ifdotpy/layr/commit/2cb16561416191846fc8fe3c4c3efe4764f94fda))
* **gateway:** a release file upload goes again while the gateway restarts ([#351](https://github.com/ifdotpy/layr/issues/351)) ([39b58f6](https://github.com/ifdotpy/layr/commit/39b58f634668b9a0fbc563c5b9c10f0e56de8a74))
* **privs:** a command of the caller runs with the caller's PATH, and init --from-git names the git error ([#354](https://github.com/ifdotpy/layr/issues/354)) ([e72c6aa](https://github.com/ifdotpy/layr/commit/e72c6aaa87898ceeac01b87d1ae68916c1c580cd))
* **release:** release attach uploads its public copies without the project lock ([#361](https://github.com/ifdotpy/layr/issues/361)) ([5a1bd31](https://github.com/ifdotpy/layr/commit/5a1bd31ce601e54ce92f9e3f29b5522614066afd))
* **remote:** a chunk pack whose data is gone counts as absent, and the sweep deletes its index ([#360](https://github.com/ifdotpy/layr/issues/360)) ([eaa67f6](https://github.com/ifdotpy/layr/commit/eaa67f655a8f171f6b3a936694d578b183684dc8))
* **remote:** index write takes no project lock, writes the heads first and goes on past an unreadable tree ([#359](https://github.com/ifdotpy/layr/issues/359)) ([f966715](https://github.com/ifdotpy/layr/commit/f9667151a34d8871949008c22787c83a032411b5))
* **service:** honor client tracing and decode requests once ([638d5ac](https://github.com/ifdotpy/layr/commit/638d5acc55c24ea6fcfc3cc4e7f3d23f915b185c))
* **service:** Honor client tracing and decode requests once ([#370](https://github.com/ifdotpy/layr/issues/370)) ([638d5ac](https://github.com/ifdotpy/layr/commit/638d5acc55c24ea6fcfc3cc4e7f3d23f915b185c))
* **trust:** check the whole record of a limited machine and drop trusts of untrusted signers ([#352](https://github.com/ifdotpy/layr/issues/352)) ([b182e74](https://github.com/ifdotpy/layr/commit/b182e74cfc99d9bd949926fb31fab94b9a763b52))


### Performance

* **apfs:** line copies clone hard-linked files one by one instead of copying the whole tree ([#355](https://github.com/ifdotpy/layr/issues/355)) ([bd26fb1](https://github.com/ifdotpy/layr/commit/bd26fb1f59fff4c324a2581b148ae054bc01ed56))
* **overlay:** Measure cache sizes only when requested ([#365](https://github.com/ifdotpy/layr/issues/365)) ([e3c4064](https://github.com/ifdotpy/layr/commit/e3c4064812fce07c7891f4d07618d4a150e6d04f))


### Code Refactoring

* **remote:** remove the Desk v1 import ([#357](https://github.com/ifdotpy/layr/issues/357)) ([a33df93](https://github.com/ifdotpy/layr/commit/a33df93b5c8610f262d75be3fe5c8a9cc07f6a8d))

## [0.36.0](https://github.com/ifdotpy/layr/compare/v0.35.0...v0.36.0) (2026-11-06)


### Features

* **probes:** a structure snapshot diff matches lines without their indent ([#350](https://github.com/ifdotpy/layr/issues/350)) ([9e9261f](https://github.com/ifdotpy/layr/commit/9e9261fe415f6219d74eea46f844f8ce3bb21f5e))
* **review:** change diff --since-review --person &lt;login&gt; starts at that person's approval ([#342](https://github.com/ifdotpy/layr/issues/342)) ([5c2670d](https://github.com/ifdotpy/layr/commit/5c2670db0da16920f94a0e59792721b9bc67e310))


### Bug Fixes

* **gateway:** a delete error names its key and the gateway's answer; DELETE is retried like other idempotent requests ([#345](https://github.com/ifdotpy/layr/issues/345)) ([dfdd0a8](https://github.com/ifdotpy/layr/commit/dfdd0a8cc6b6b9fb32e10ebb5348a7ae47a0a247))


### Performance

* **model:** merge_base is linear; trusted_writers_checked skips a second signature check ([#344](https://github.com/ifdotpy/layr/issues/344)) ([eed71bb](https://github.com/ifdotpy/layr/commit/eed71bbc5bd32bff3e1ab2a77a15ac9785b14de3))

## [0.35.0](https://github.com/ifdotpy/layr/compare/v0.34.0...v0.35.0) (2026-11-06)


### Features

* **caches:** a cargo unit whose old sources the new line has moves with it ([#340](https://github.com/ifdotpy/layr/issues/340)) ([6c4d042](https://github.com/ifdotpy/layr/commit/6c4d04260c35701462f42f5fe07909102346a50e))
* **caches:** save --caches --save-back &lt;line&gt; gives a CI job's caches back ([#336](https://github.com/ifdotpy/layr/issues/336)) ([c534759](https://github.com/ifdotpy/layr/commit/c534759cfa15214fddcfa4d982fb5deac837812f))
* **remote:** a broker machine trusts CI jobs inside a delegation ([#338](https://github.com/ifdotpy/layr/issues/338)) ([94e3d9c](https://github.com/ifdotpy/layr/commit/94e3d9c7d53089399aa6c593a858f74c85864847))
* **remote:** limited machine trust for CI jobs: an end, a role, the overlays, and untrust ([#335](https://github.com/ifdotpy/layr/issues/335)) ([e2c4fd8](https://github.com/ifdotpy/layr/commit/e2c4fd8f4a8bfa1e577dbcb45eb4285f2ea187cb))


### Bug Fixes

* **caches:** the cargo prune keeps the build unit of a crate with a cdylib ([#337](https://github.com/ifdotpy/layr/issues/337)) ([786f6ff](https://github.com/ifdotpy/layr/commit/786f6ff8ecf10be009ddae354dc7cfbbef04e8c4))
* **remote:** a push whose base tree is gone uploads a complete tree; a line without a folder can be deleted ([#343](https://github.com/ifdotpy/layr/issues/343)) ([fed3bc7](https://github.com/ifdotpy/layr/commit/fed3bc71f7dc8cd6ffb9414fd74afe1458cdeae6))
* **remote:** the first fetch of an overlay layer writes its seen-records file ([#339](https://github.com/ifdotpy/layr/issues/339)) ([5662c9b](https://github.com/ifdotpy/layr/commit/5662c9be7106b87a2b8c5dbd6dd24fc96be440bf))

## [0.34.0](https://github.com/ifdotpy/layr/compare/v0.33.0...v0.34.0) (2026-11-06)


### Features

* **caches:** a sweep entry with its own target folder, command and env ([#332](https://github.com/ifdotpy/layr/issues/332)) ([fd87e6f](https://github.com/ifdotpy/layr/commit/fd87e6f5f8683eb4bc753610622404e688a69720))
* **change:** change diff --since-review starts at the version you approved ([#326](https://github.com/ifdotpy/layr/issues/326)) ([7d357ab](https://github.com/ifdotpy/layr/commit/7d357ab768943cc4a1228c9ae51b6e6e37019bc4))
* **merge:** a protected merge needs a passing check on each platform of checks.platforms ([#325](https://github.com/ifdotpy/layr/issues/325)) ([c9b85e7](https://github.com/ifdotpy/layr/commit/c9b85e7f38e618e0b30935037aa9cab3bfa2271f))
* **probes:** HTML structure snapshots drop generated ids, times and ignored attributes ([#327](https://github.com/ifdotpy/layr/issues/327)) ([217ff18](https://github.com/ifdotpy/layr/commit/217ff18e8b83ef098d01cc798a85233e81f6c752))


### Bug Fixes

* **caches:** gc=lru removes whole build units and the folders it empties ([#330](https://github.com/ifdotpy/layr/issues/330)) ([9d001fb](https://github.com/ifdotpy/layr/commit/9d001fba9748c78c768b6ebf4665605e8aca59aa))
* **gateway:** reads and create-only writes are asked again while the gateway restarts ([#329](https://github.com/ifdotpy/layr/issues/329)) ([3cd92e8](https://github.com/ifdotpy/layr/commit/3cd92e8014fb66221f5d521112b718bfe1c1713f))
* **paths:** one argument with many lines names the cause ([#328](https://github.com/ifdotpy/layr/issues/328)) ([aa94d71](https://github.com/ifdotpy/layr/commit/aa94d712bd848ed1f6a72078cec8284e4645036e))
* **release:** public release files reach the gateway at the root of the store ([#324](https://github.com/ifdotpy/layr/issues/324)) ([2162af3](https://github.com/ifdotpy/layr/commit/2162af3b4bc13a3c525c6f8a3452f85bf68643aa))
* **remote:** a 404 that says no such project is an error, not a missing object ([#334](https://github.com/ifdotpy/layr/issues/334)) ([7231496](https://github.com/ifdotpy/layr/commit/72314966d04c2dbefb64706bc4b836b9cf83423c))
* **revs:** a Git commit id with several states resolves to one of them ([#333](https://github.com/ifdotpy/layr/issues/333)) ([7dc73e5](https://github.com/ifdotpy/layr/commit/7dc73e5d90cdaf8279a6c54e70cd8d3fc36597e0))

## [0.33.0](https://github.com/ifdotpy/layr/compare/v0.32.0...v0.33.0) (2026-11-06)


### Features

* **checks:** checks.after runs a check only after the checks it needs passed ([#316](https://github.com/ifdotpy/layr/issues/316)) ([2781b1b](https://github.com/ifdotpy/layr/commit/2781b1b689b8993ea94d350b46b271deb48a3f35))


### Bug Fixes

* **remote:** a Git pack that lists commits it does not hold does not stop a clone ([#321](https://github.com/ifdotpy/layr/issues/321)) ([9d29fd2](https://github.com/ifdotpy/layr/commit/9d29fd20d664f7c72dbc763092a43dd73ebb3bef))


### Performance

* **remote:** bound transfer memory and zstd decoding, size the retest gate to the host ([#319](https://github.com/ifdotpy/layr/issues/319)) ([3febac2](https://github.com/ifdotpy/layr/commit/3febac28c7338c27c6e386b7d00794574cf76692))

## [0.32.0](https://github.com/ifdotpy/layr/compare/v0.31.0...v0.32.0) (2026-11-06)


### Features

* **daemon:** a daily garbage report instead of the hourly repair ([#315](https://github.com/ifdotpy/layr/issues/315)) ([d117748](https://github.com/ifdotpy/layr/commit/d11774811a55d82d5e1c41e89a6607b8897aa8b4))
* **ownership:** free data in the operation that makes it dead ([#304](https://github.com/ifdotpy/layr/issues/304)) ([3ed4f30](https://github.com/ifdotpy/layr/commit/3ed4f301223f95fd1c6d8fc5b94bef4920fc0026))
* **queue:** push merged lines and apply person requests in the daemon ([#311](https://github.com/ifdotpy/layr/issues/311)) ([740b2fa](https://github.com/ifdotpy/layr/commit/740b2fad53746a6918935864f0438e042a010353))
* **release:** attach --public-files writes plaintext release files for the gateway ([#314](https://github.com/ifdotpy/layr/issues/314)) ([c12637c](https://github.com/ifdotpy/layr/commit/c12637cc5eb8a946810074ff91d28ffc6d2604fe))


### Bug Fixes

* **cache:** a process that only reads a cache folder does not stop its save ([#306](https://github.com/ifdotpy/layr/issues/306)) ([0de0f1d](https://github.com/ifdotpy/layr/commit/0de0f1de581edcfc589f1f5333c3d054c4f0c3b8))
* **records:** parse floats exactly; a bad check digest no longer stops a fetch ([#317](https://github.com/ifdotpy/layr/issues/317)) ([fdcff0f](https://github.com/ifdotpy/layr/commit/fdcff0f206da5f870f6f549a2cca12f66381fa46))
* **remote:** a cache state with a missing chunk fails before its files are read, once ([#309](https://github.com/ifdotpy/layr/issues/309)) ([bb0f435](https://github.com/ifdotpy/layr/commit/bb0f4357e26de97c4eefdd1b92bae212a7a49899))
* **remote:** a sweep releases a dead chunk only after a second pass 2 hours later ([#310](https://github.com/ifdotpy/layr/issues/310)) ([475f0f9](https://github.com/ifdotpy/layr/commit/475f0f9004f8e33612f6ba0ad0542dc1bc92ce60))


### Performance

* **du:** scan btrfs metadata in bulk and size workers to the machine ([#308](https://github.com/ifdotpy/layr/issues/308)) ([071a6c6](https://github.com/ifdotpy/layr/commit/071a6c6a0d34f77c696a55cd26fe57118d238abe))
* **remote:** read record segments 32 at a time ([#313](https://github.com/ifdotpy/layr/issues/313)) ([4cc3357](https://github.com/ifdotpy/layr/commit/4cc33572df4a2fd493255d81224a87e7e3a6b259))
* **service:** run background work at lowered CPU and I/O priority ([#318](https://github.com/ifdotpy/layr/issues/318)) ([0a6ef8f](https://github.com/ifdotpy/layr/commit/0a6ef8f811b3e8fc24da1c350daced83cf3e7ca1))

## [0.31.0](https://github.com/ifdotpy/layr/compare/v0.30.1...v0.31.0) (2026-11-05)


### Features

* **remote:** clone and fetch --heads restore only the heads of the lines ([#299](https://github.com/ifdotpy/layr/issues/299)) ([319d793](https://github.com/ifdotpy/layr/commit/319d793ce75dd53315d1bde9ee5dc9957e306205))


### Bug Fixes

* **caches:** a cache saved after a change gives its source times when older caches saw other bytes ([#305](https://github.com/ifdotpy/layr/issues/305)) ([d645233](https://github.com/ifdotpy/layr/commit/d6452335f3bae07d57338ef2864b220e88f2940e))
* **checks:** a check that starts cold gives its cache back too ([#302](https://github.com/ifdotpy/layr/issues/302)) ([9bf1ca8](https://github.com/ifdotpy/layr/commit/9bf1ca8c7e52a724b22bfe029ba16e09b474571d))
* **gateway:** ask a busy gateway again ([#303](https://github.com/ifdotpy/layr/issues/303)) ([fd5f01c](https://github.com/ifdotpy/layr/commit/fd5f01c73a7425b995135a91517e85eda9a0114a))
* **remote:** the cache sweep deletes parts that no live tree needs ([#301](https://github.com/ifdotpy/layr/issues/301)) ([a6aaf03](https://github.com/ifdotpy/layr/commit/a6aaf03588437333ba63705fc448d99765353cf5))
* **trash:** an entry that another emptier deleted is no failure ([#297](https://github.com/ifdotpy/layr/issues/297)) ([c8446c5](https://github.com/ifdotpy/layr/commit/c8446c513ae1f19124b4a8c32637d7b2320022c5))


### Performance

* **remote:** an idle fetch or push reads no record segment again ([#296](https://github.com/ifdotpy/layr/issues/296)) ([34142f3](https://github.com/ifdotpy/layr/commit/34142f3125dde37d8b81e81dfb4a59a7a3bd823a))

## [0.30.1](https://github.com/ifdotpy/layr/compare/v0.30.0...v0.30.1) (2026-11-05)


### Bug Fixes

* **follow:** the prune of the background pass gets 10 min, not the 120 s of a command ([#294](https://github.com/ifdotpy/layr/issues/294)) ([4be07b4](https://github.com/ifdotpy/layr/commit/4be07b4921fb1392d5198e0edb2141cfc69bb346))

## [0.30.0](https://github.com/ifdotpy/layr/compare/v0.29.1...v0.30.0) (2026-11-05)


### Features

* **checks:** warm check copies that give their caches back, and checks run --state ([#286](https://github.com/ifdotpy/layr/issues/286)) ([8685476](https://github.com/ifdotpy/layr/commit/868547658a1a7a7303952acf9e6510b5dc593adb))


### Bug Fixes

* **caches:** take the cache saved with a line's head, and give new readers caches at push ([#285](https://github.com/ifdotpy/layr/issues/285)) ([84c590f](https://github.com/ifdotpy/layr/commit/84c590f8e81653f1bcca02f85ecc7387945a48a3))
* **push:** move cache files that a push before chunks left in parts to chunks ([#291](https://github.com/ifdotpy/layr/issues/291)) ([ea59cad](https://github.com/ifdotpy/layr/commit/ea59cadf21dc5250dd3e67dca8fcc71d92773495))
* **remote:** clones that take only the caches they use, and survive a fresh trust or a sweep ([#289](https://github.com/ifdotpy/layr/issues/289)) ([4e3b6ce](https://github.com/ifdotpy/layr/commit/4e3b6cee99acf3cb710ff2732e09bb66c4de218d))

## [0.29.1](https://github.com/ifdotpy/layr/compare/v0.29.0...v0.29.1) (2026-11-05)


### Bug Fixes

* **follow:** a build that does not finish leaves the line marked, so the next pass builds again ([#288](https://github.com/ifdotpy/layr/issues/288)) ([3046664](https://github.com/ifdotpy/layr/commit/3046664d6e53d715da89570bb53f72eac8fdb9ea))

## [0.29.0](https://github.com/ifdotpy/layr/compare/v0.28.0...v0.29.0) (2026-11-05)


### Features

* **checks:** platforms in check results, and checks pending for CI ([#272](https://github.com/ifdotpy/layr/issues/272)) ([49549dd](https://github.com/ifdotpy/layr/commit/49549dd2afc3fc1f7a21139d1f2240c6c623eee6))


### Bug Fixes

* **follow:** the pass after a local merge builds the caches of the new head ([#283](https://github.com/ifdotpy/layr/issues/283)) ([9674131](https://github.com/ifdotpy/layr/commit/967413142ef7853d6b6a5b2fca09aac08d6d1f4c))
* **push:** fail when another store writes as this machine ([#280](https://github.com/ifdotpy/layr/issues/280)) ([5fafaf9](https://github.com/ifdotpy/layr/commit/5fafaf9af9da2dbf8b12b501d78a8e6c431eeeba))
* **remote:** gc of a file store does not fail on a put in flight ([#278](https://github.com/ifdotpy/layr/issues/278)) ([8043980](https://github.com/ifdotpy/layr/commit/804398035c640654612793d0821a3ff7199c785e))

## [0.28.0](https://github.com/ifdotpy/layr/compare/v0.27.0...v0.28.0) (2026-11-05)


### Features

* **remote:** Store cache layers as content-defined chunks in pack objects ([#270](https://github.com/ifdotpy/layr/issues/270)) ([4923fc9](https://github.com/ifdotpy/layr/commit/4923fc9b6f046240859b364465158b910ee94423))


### Bug Fixes

* **follow:** a push over another remote of the same repository is a cache source ([#279](https://github.com/ifdotpy/layr/issues/279)) ([1770ddb](https://github.com/ifdotpy/layr/commit/1770ddb139bbad8d741f32f916851bea45ba3102))

## [0.27.0](https://github.com/ifdotpy/layr/compare/v0.26.0...v0.27.0) (2026-11-05)


### Features

* **remote:** a push deletes the dead cache states in the store ([#269](https://github.com/ifdotpy/layr/issues/269)) ([b508660](https://github.com/ifdotpy/layr/commit/b508660409b0f6ea43ff77e9facdc7cd1a17d410))


### Bug Fixes

* **cache:** a source file with other bytes looks newer than the taken cache ([#276](https://github.com/ifdotpy/layr/issues/276)) ([71b9091](https://github.com/ifdotpy/layr/commit/71b9091ce34158794e8854a567bdd6a3df93bb5d))
* **follow:** an up-to-date pass saves the caches when the head has none ([#275](https://github.com/ifdotpy/layr/issues/275)) ([c6611b2](https://github.com/ifdotpy/layr/commit/c6611b216b492746ccfc2ae18baa7a93102ed93f))
* **ignore:** honour .git/info/exclude and the user's core.excludesFile ([#267](https://github.com/ifdotpy/layr/issues/267)) ([fd71b50](https://github.com/ifdotpy/layr/commit/fd71b509f4adcb49d839b109cefed6cb2f01f101))

## [0.26.0](https://github.com/ifdotpy/layr/compare/v0.25.0...v0.26.0) (2026-11-04)


### Features

* **cache:** environment and toolchain in the cache key, named mismatches ([#260](https://github.com/ifdotpy/layr/issues/260)) ([dd6eb6c](https://github.com/ifdotpy/layr/commit/dd6eb6c6ef54696fe811ec0a564860eb47691086))
* **cache:** fsck --caches reports the cache data that nothing keeps ([#268](https://github.com/ifdotpy/layr/issues/268)) ([8cd57d4](https://github.com/ifdotpy/layr/commit/8cd57d458478a19bf676a0204618e8b5094098ec))
* **cache:** one cache overlay line per line and platform ([#259](https://github.com/ifdotpy/layr/issues/259)) ([e727b45](https://github.com/ifdotpy/layr/commit/e727b45879d347dd482d3a767baa9095a9ed99cb))
* **project:** delete a project without lines ([#258](https://github.com/ifdotpy/layr/issues/258)) ([fdfc8f4](https://github.com/ifdotpy/layr/commit/fdfc8f4c6a6da18f3667be0a580c1ec5504b2a74))
* **remote:** keep file times in store trees ([#262](https://github.com/ifdotpy/layr/issues/262)) ([e39850c](https://github.com/ifdotpy/layr/commit/e39850c75c2f223702ebb15e3cbd4ad088460f7b))
* **retest:** doctor names compiled-in paths and gives the run-time form ([#261](https://github.com/ifdotpy/layr/issues/261)) ([5fc91d9](https://github.com/ifdotpy/layr/commit/5fc91d981640767f89cca8568b887633c6f46227))


### Bug Fixes

* **cache:** line delete deletes the line's cache states at once ([#264](https://github.com/ifdotpy/layr/issues/264)) ([93f0054](https://github.com/ifdotpy/layr/commit/93f00548f7621c0aa6b85a5d7ee224d7084dc980))
* **follow:** one source line with an error no longer stops the cache step ([#263](https://github.com/ifdotpy/layr/issues/263)) ([144fd8d](https://github.com/ifdotpy/layr/commit/144fd8d6ed6ec0622cb0fe92bfbdbd8d8b65657f))

## [0.25.0](https://github.com/ifdotpy/layr/compare/v0.24.0...v0.25.0) (2026-11-04)


### Features

* **init:** Make a project from a Git checkout in place ([#236](https://github.com/ifdotpy/layr/issues/236)) ([ffbf676](https://github.com/ifdotpy/layr/commit/ffbf676b5fb2ba07c35c561f70a788bd76cc9d26))


### Bug Fixes

* **cache:** Make stale the cargo units that name the place of their build when a line takes a cache ([#246](https://github.com/ifdotpy/layr/issues/246)) ([eee525f](https://github.com/ifdotpy/layr/commit/eee525fe27b8abdc83216239c7c7ebfa88faf3f4))
* **cli:** Name a full disk when a command fails on it ([#249](https://github.com/ifdotpy/layr/issues/249)) ([776617c](https://github.com/ifdotpy/layr/commit/776617cf1484cde9e39e9f26c6ff64c1772cf837))
* **follow:** an untracked file does not skip the pass ([#257](https://github.com/ifdotpy/layr/issues/257)) ([77ba782](https://github.com/ifdotpy/layr/commit/77ba782ed2b2c63531b238b3325a4bb331b1784a))
* **follow:** an untracked file does not skip the pass; init accepts a root-only cache rule ([77ba782](https://github.com/ifdotpy/layr/commit/77ba782ed2b2c63531b238b3325a4bb331b1784a))
* **git:** Write the .git folder of a line again when a killed command left its old index ([#250](https://github.com/ifdotpy/layr/issues/250)) ([f54ca0f](https://github.com/ifdotpy/layr/commit/f54ca0f852052ba4c2f8484e16d2dbbb9d5c1c3d))
* **replay:** stop the chain at the upstream's states after a merge of it ([#253](https://github.com/ifdotpy/layr/issues/253)) ([5d8d09c](https://github.com/ifdotpy/layr/commit/5d8d09c13c5695d419ecb57836cd5e5b1c563b98)), closes [#251](https://github.com/ifdotpy/layr/issues/251)
* **service:** finish running requests on a stop and report a request panic ([#255](https://github.com/ifdotpy/layr/issues/255)) ([41c6201](https://github.com/ifdotpy/layr/commit/41c620102fe2fa911e7710ffc5533685b43d9cdc))
* **service:** name a request's command in the project lock holder ([#254](https://github.com/ifdotpy/layr/issues/254)) ([a823059](https://github.com/ifdotpy/layr/commit/a823059f2a82dff9aada4c9f0cd1a9e4d2e1a3e3)), closes [#252](https://github.com/ifdotpy/layr/issues/252)


### Performance

* **copy:** Compare the bytes of the copied files on four threads instead of hashing each side ([#247](https://github.com/ifdotpy/layr/issues/247)) ([1b24a20](https://github.com/ifdotpy/layr/commit/1b24a20844397e6c09a459c04a179124edf61f76))
* **free:** complete bases table, queue only what no layer holds, gc checks the table ([#202](https://github.com/ifdotpy/layr/issues/202)) ([2165940](https://github.com/ifdotpy/layr/commit/2165940086586074bb33cde9fad07f26c9879b9e))
* **trash:** Empty a folder of many entries on four threads on APFS ([#248](https://github.com/ifdotpy/layr/issues/248)) ([2e709d6](https://github.com/ifdotpy/layr/commit/2e709d6d21faadbd561d38aa0c667e5919500977))

## [0.24.0](https://github.com/ifdotpy/layr/compare/v0.23.0...v0.24.0) (2026-11-04)


### Features

* **cache:** npm adapter: prune offline, warm online ([#233](https://github.com/ifdotpy/layr/issues/233)) ([5c6d73f](https://github.com/ifdotpy/layr/commit/5c6d73f3a2cfe5817a320567df65079ca1def6f2))
* **follow:** the follow pass builds the standard commands before it saves the caches ([#232](https://github.com/ifdotpy/layr/issues/232)) ([6188ebc](https://github.com/ifdotpy/layr/commit/6188ebc85992a3d24cc5c59501d023d13a8bb1f5))


### Bug Fixes

* **retest:** find cargo through rustup, name install failures, write no file on a protected line ([#237](https://github.com/ifdotpy/layr/issues/237)) ([31b3b85](https://github.com/ifdotpy/layr/commit/31b3b85732a9d2b05967fc81c8c2f7bfee8f6fbd))
* **save:** Count the lines of the saved state in the save summary on macOS ([#239](https://github.com/ifdotpy/layr/issues/239)) ([105178f](https://github.com/ifdotpy/layr/commit/105178f2bb8b2a2ba81e6189b4afc564f9b19fe7))

## [0.23.0](https://github.com/ifdotpy/layr/compare/v0.22.2...v0.23.0) (2026-11-04)


### Features

* **retest:** init sets up follow, the sweep list and warm thin caches ([#197](https://github.com/ifdotpy/layr/issues/197)) ([e5eb0c5](https://github.com/ifdotpy/layr/commit/e5eb0c523156e24553c39a9e4cb2f4f062c7e22a))


### Bug Fixes

* **git:** Import a fetched branch on first use, and update the git refs of lines after a fetch ([#231](https://github.com/ifdotpy/layr/issues/231)) ([18ab954](https://github.com/ifdotpy/layr/commit/18ab954964c1c7a804436d8d9e69a22e69ae2df8))
* **save:** Run the checks of a named save once, and finish it after the lock ([#224](https://github.com/ifdotpy/layr/issues/224)) ([520bf68](https://github.com/ifdotpy/layr/commit/520bf68e1e728f007475b3b7ecc0f39b21edcfa3))


### Performance

* **hash:** Purpose-named hashers crate; BLAKE3 for local checks, Fx for local maps ([#234](https://github.com/ifdotpy/layr/issues/234)) ([94daee4](https://github.com/ifdotpy/layr/commit/94daee49ace44e6265c21dd843fda7527077cbfc))

## [0.22.2](https://github.com/ifdotpy/layr/compare/v0.22.1...v0.22.2) (2026-11-04)


### Bug Fixes

* **cache:** prune removes target folders that no sweep command makes after a week ([#217](https://github.com/ifdotpy/layr/issues/217)) ([12a1dd9](https://github.com/ifdotpy/layr/commit/12a1dd99c1499614e82bd8d8daa95f21107d764b))
* **gc:** Free the states of deleted lines when they leave the undo ring ([#212](https://github.com/ifdotpy/layr/issues/212)) ([cdf9c9b](https://github.com/ifdotpy/layr/commit/cdf9c9ba1d998c17b6126ec13483b7b159f6c070))
* **gc:** Plan gc --repair again instead of replaying under the project lock ([#215](https://github.com/ifdotpy/layr/issues/215)) ([50bcdaf](https://github.com/ifdotpy/layr/commit/50bcdaf841a0918554db8cb7fe25a5301247e80d)), closes [#194](https://github.com/ifdotpy/layr/issues/194)
* **retest:** bound cargo listings and e2e processes by a time limit ([#208](https://github.com/ifdotpy/layr/issues/208)) ([90799c7](https://github.com/ifdotpy/layr/commit/90799c75549599477fa67971066b847dc158872a))


### Performance

* **db:** Cache prepared SQLite statements ([#216](https://github.com/ifdotpy/layr/issues/216)) ([42d2407](https://github.com/ifdotpy/layr/commit/42d24076d4872de0688a0f7854e2814724efbfee)), closes [#194](https://github.com/ifdotpy/layr/issues/194)
* **line:** Add only the late changes when a line delete finds its folder changed ([#218](https://github.com/ifdotpy/layr/issues/218)) ([1d9507a](https://github.com/ifdotpy/layr/commit/1d9507acc833bb83324b9c6100feddcaf45ff9f5)), closes [#194](https://github.com/ifdotpy/layr/issues/194)
* **line:** Start a new line at the state it read, without a retry ([#214](https://github.com/ifdotpy/layr/issues/214)) ([49a706f](https://github.com/ifdotpy/layr/commit/49a706f92eaf55a17059b1a092c4b0907779e374))
* **save:** Snapshot the folder and compare it with the head before the lock in save --caches ([43ebdfe](https://github.com/ifdotpy/layr/commit/43ebdfe34b3f5379dc76a96387999e8c73aad0fb)), closes [#194](https://github.com/ifdotpy/layr/issues/194)
* **save:** Snapshot the folder before the project lock in save --caches ([#223](https://github.com/ifdotpy/layr/issues/223)) ([43ebdfe](https://github.com/ifdotpy/layr/commit/43ebdfe34b3f5379dc76a96387999e8c73aad0fb))

## [0.22.1](https://github.com/ifdotpy/layr/compare/v0.22.0...v0.22.1) (2026-11-04)


### Performance

* **gc:** Plan gc --repair before the project lock and read overlays once ([#210](https://github.com/ifdotpy/layr/issues/210)) ([0c9ef96](https://github.com/ifdotpy/layr/commit/0c9ef9694b36aa1beef0790134aac0b23f6f9940)), closes [#194](https://github.com/ifdotpy/layr/issues/194)

## [0.22.0](https://github.com/ifdotpy/layr/compare/v0.21.0...v0.22.0) (2026-11-04)


### Features

* **store:** Move a project to another volume ([#185](https://github.com/ifdotpy/layr/issues/185)) ([eef3a84](https://github.com/ifdotpy/layr/commit/eef3a84e0dfa0df1aa2550f6f24bc1391104a3d6))


### Performance

* **line:** unseal cache copies in one pass, skip the ownership walk of a clone ([#198](https://github.com/ifdotpy/layr/issues/198)) ([380ded1](https://github.com/ifdotpy/layr/commit/380ded144b6a91c044caf973706e79cd8b903b48))
* **lock:** Name the lock holder and save a deleted line's work before the lock ([#204](https://github.com/ifdotpy/layr/issues/204)) ([62ae203](https://github.com/ifdotpy/layr/commit/62ae2033bc5d93d24d37da1be27a1cc6590342a6))
* **lock:** Plan git imports with no project lock, write them in short chunks ([b67c78d](https://github.com/ifdotpy/layr/commit/b67c78d48062892eeb812a53088e99c6fd2f6c5e)), closes [#194](https://github.com/ifdotpy/layr/issues/194)
* **lock:** Skip the metadata check under the lock after a pre-lock compare ([#205](https://github.com/ifdotpy/layr/issues/205)) ([51377d4](https://github.com/ifdotpy/layr/commit/51377d469b006a8748d8a65bbfe3113d77dd5aac)), closes [#194](https://github.com/ifdotpy/layr/issues/194)
* **lock:** Transfer before the project lock in git fetch, pull and push ([#206](https://github.com/ifdotpy/layr/issues/206)) ([b67c78d](https://github.com/ifdotpy/layr/commit/b67c78d48062892eeb812a53088e99c6fd2f6c5e))
* **lock:** Upload and materialize store remotes outside the project lock ([#209](https://github.com/ifdotpy/layr/issues/209)) ([a539099](https://github.com/ifdotpy/layr/commit/a539099dba46502d227b321aaa0f24c49e3d09b2)), closes [#194](https://github.com/ifdotpy/layr/issues/194)
* **lock:** Write working folders under a line lock, commit under the project lock ([#200](https://github.com/ifdotpy/layr/issues/200)) ([39446b9](https://github.com/ifdotpy/layr/commit/39446b9abf236825acd68fcaf85c78a428497732))
* **save:** Prepare a named save's index and compare before the project lock ([#207](https://github.com/ifdotpy/layr/issues/207)) ([9173c70](https://github.com/ifdotpy/layr/commit/9173c70cabafbb07f40256a6f810e5f78a75eaf6))
* **status:** Compute line overlaps in under a second in a large project ([#201](https://github.com/ifdotpy/layr/issues/201)) ([2bf3238](https://github.com/ifdotpy/layr/commit/2bf3238322f126cedf006db11e4fed8b4b60d20c))

## [0.21.0](https://github.com/ifdotpy/layr/compare/v0.20.0...v0.21.0) (2026-11-04)


### Features

* **cache:** adapters that prune cache folders to the live set ([#169](https://github.com/ifdotpy/layr/issues/169)) ([23ade85](https://github.com/ifdotpy/layr/commit/23ade85ef9b7d067c1e82af78a75283d9c9146f0))
* **storage:** Copy a project to another file system with its sharing ([#177](https://github.com/ifdotpy/layr/issues/177)) ([055238c](https://github.com/ifdotpy/layr/commit/055238c75419e0147b742fcfa45f734d31959f2b))


### Bug Fixes

* **apfs:** Treat an entry that goes away during a thin copy as a change ([#191](https://github.com/ifdotpy/layr/issues/191)) ([b50323f](https://github.com/ifdotpy/layr/commit/b50323f7df4a2363f61a907fda3404d85764c580))
* **cache:** Never swap a cache folder that a process uses ([#190](https://github.com/ifdotpy/layr/issues/190)) ([ff44c80](https://github.com/ifdotpy/layr/commit/ff44c8073fe0a7a51abc5f53f94ab28a9bdfe076))
* **cache:** report walk errors in regenerable_by_walk ([#187](https://github.com/ifdotpy/layr/issues/187)) ([826a2bd](https://github.com/ifdotpy/layr/commit/826a2bd49295a8e6fc33aa5bbbf191ed881d7d39))
* **overlayfs:** take caches as a lower layer, no copy at line new ([#184](https://github.com/ifdotpy/layr/issues/184)) ([a61c7ab](https://github.com/ifdotpy/layr/commit/a61c7ab65afac391ef22416cc9ad5e1ae321581c))
* **worktree:** Replace a hard-linked file by rename, not by a write in place ([#188](https://github.com/ifdotpy/layr/issues/188)) ([5d1fc13](https://github.com/ifdotpy/layr/commit/5d1fc13cf6054a3f200b9bb8de0e79e0a406cfc8))


### Performance

* **line:** copy warm caches once, lock only the commit of line new ([#196](https://github.com/ifdotpy/layr/issues/196)) ([7a43657](https://github.com/ifdotpy/layr/commit/7a436577ebf4d5bcee4199669b4d1f6cccf52a90)), closes [#194](https://github.com/ifdotpy/layr/issues/194)

## [0.20.0](https://github.com/ifdotpy/layr/compare/v0.19.1...v0.20.0) (2026-11-03)


### Features

* **overlay:** Remove a cache overlay; list and repair agree on lines without its cache path ([#168](https://github.com/ifdotpy/layr/issues/168)) ([776d9ca](https://github.com/ifdotpy/layr/commit/776d9ca4af9e746a70e53d50885d7710bb8b7ae4))
* **store:** Volumes: place projects on several file systems ([#176](https://github.com/ifdotpy/layr/issues/176)) ([b49c711](https://github.com/ifdotpy/layr/commit/b49c71133ca286cf2eee3ed72aa085130f44478b))


### Bug Fixes

* **cache:** keep regenerable folders out of states without save --caches ([#178](https://github.com/ifdotpy/layr/issues/178)) ([a930bc0](https://github.com/ifdotpy/layr/commit/a930bc09a832103f54a06888cb9974fcb6d6f155))
* **save:** Save every cache that --cache names ([#175](https://github.com/ifdotpy/layr/issues/175)) ([f424905](https://github.com/ifdotpy/layr/commit/f424905ded7b28d7384ba366ef31f6b5d8a0ee2a))


### Performance

* Pick only the changed paths; reset to an equal tree moves only the head ([#172](https://github.com/ifdotpy/layr/issues/172)) ([c25f574](https://github.com/ifdotpy/layr/commit/c25f5742c49301ae8de7d1146e52873a56479d81))

## [0.19.1](https://github.com/ifdotpy/layr/compare/v0.19.0...v0.19.1) (2026-11-03)


### Bug Fixes

* **daemon:** Set the store in the LaunchAgent; follow warns without a daemon ([#166](https://github.com/ifdotpy/layr/issues/166)) ([e56e3be](https://github.com/ifdotpy/layr/commit/e56e3be29510fc7598f65a6d2513526aa73d13bf))
* **undo:** Undo the newest operation, an automatic save too; pick names kept files ([#170](https://github.com/ifdotpy/layr/issues/170)) ([b22717d](https://github.com/ifdotpy/layr/commit/b22717da68fc044d3812e981f27d9b49c1745308))


### Performance

* **gc:** Check imported states with one git process; report the bytes that freeing gives back ([#179](https://github.com/ifdotpy/layr/issues/179)) ([1a553b3](https://github.com/ifdotpy/layr/commit/1a553b34e712c0c9e42a227b8ad8a9bc244d02d5))

## [0.19.0](https://github.com/ifdotpy/layr/compare/v0.18.1...v0.19.0) (2026-11-03)


### ⚠ BREAKING CHANGES

* **gc:** Free states when their last owner goes ([#135](https://github.com/ifdotpy/layr/issues/135))

### Features

* **gc:** Free states when their last owner goes ([#135](https://github.com/ifdotpy/layr/issues/135)) ([5d611f7](https://github.com/ifdotpy/layr/commit/5d611f718bc5f84903eb3006901cea5bdbf578ce))


### Bug Fixes

* **git:** Keep imported history as records and build trees from git on read ([#157](https://github.com/ifdotpy/layr/issues/157)) ([854aa70](https://github.com/ifdotpy/layr/commit/854aa7069ebefa2dc428bbba71d5e4f00eea781a))

## [0.18.1](https://github.com/ifdotpy/layr/compare/v0.18.0...v0.18.1) (2026-11-03)


### Bug Fixes

* **build:** Take the build identity from the environment, never from .git ([#159](https://github.com/ifdotpy/layr/issues/159)) ([76c1fd6](https://github.com/ifdotpy/layr/commit/76c1fd6e52b94e300f58bcf44a1cbc9733865e41))
* **undo:** Point the line's .git at the restored head ([#163](https://github.com/ifdotpy/layr/issues/163)) ([7dddfd7](https://github.com/ifdotpy/layr/commit/7dddfd721c0d715b1414caf3f6c05c36b750721c))

## [0.18.0](https://github.com/ifdotpy/layr/compare/v0.17.0...v0.18.0) (2026-11-03)


### Features

* **retest:** doctor flags build scripts that watch .git ([#160](https://github.com/ifdotpy/layr/issues/160)) ([bb0b37b](https://github.com/ifdotpy/layr/commit/bb0b37b6f427cf4ee4978cdd70505ed802761e38))


### Bug Fixes

* **init:** Leave no partial project after a failed init ([#155](https://github.com/ifdotpy/layr/issues/155)) ([f1580ad](https://github.com/ifdotpy/layr/commit/f1580add4ceb776d87f7f1f8b3f25501ec9af61d))
* **retest:** keep incremental sessions and their locks for live units; doctor checks every profile ([#162](https://github.com/ifdotpy/layr/issues/162)) ([34c2780](https://github.com/ifdotpy/layr/commit/34c278049f38b8f42df426daa44e14a2c36ab096))

## [0.17.0](https://github.com/ifdotpy/layr/compare/v0.16.2...v0.17.0) (2026-11-03)


### Features

* layr follow, and the daemon on macOS ([#148](https://github.com/ifdotpy/layr/issues/148)) ([1aaf38d](https://github.com/ifdotpy/layr/commit/1aaf38de979823c0c3f258134015cacfaa622445))
* **retest:** init sets up a project, one build env, and a gate runner ([#149](https://github.com/ifdotpy/layr/issues/149)) ([7c3b58c](https://github.com/ifdotpy/layr/commit/7c3b58cd7d9be7147c6f4646ec58f5c14c3e412b))


### Bug Fixes

* **daemon:** Do not log a closed connection after hello as a bad request ([#156](https://github.com/ifdotpy/layr/issues/156)) ([0686bff](https://github.com/ifdotpy/layr/commit/0686bff8fb5625b359f3a7a431347c956657232e)), closes [#154](https://github.com/ifdotpy/layr/issues/154)
* **gc:** Evict only restorable states from a current store copy ([#120](https://github.com/ifdotpy/layr/issues/120)) ([2edb169](https://github.com/ifdotpy/layr/commit/2edb169bcbc2cea81b74c0e507989180f2fd4eb7))
* **retest:** sweep removes everything outside the live set ([#153](https://github.com/ifdotpy/layr/issues/153)) ([74394ee](https://github.com/ifdotpy/layr/commit/74394ee29eb053ae15fbbe42f69f527d8a1aac01))
* Stop undo before file changes when a state is missing; keep line paths consistent on a failed move ([#147](https://github.com/ifdotpy/layr/issues/147)) ([e121697](https://github.com/ifdotpy/layr/commit/e121697a75f8c4d4c1d1dbe7e5fb8998f0d3e0b5))

## [0.16.2](https://github.com/ifdotpy/layr/compare/v0.16.1...v0.16.2) (2026-11-03)


### Bug Fixes

* **caches:** The newest cache overlay state wins over an old cache of the state ([#145](https://github.com/ifdotpy/layr/issues/145)) ([f8a3d55](https://github.com/ifdotpy/layr/commit/f8a3d558b2139f4a14e9400fc2a30eacefe08fa2))

## [0.16.1](https://github.com/ifdotpy/layr/compare/v0.16.0...v0.16.1) (2026-11-02)


### Bug Fixes

* **caches:** A line from a state takes the cache saved with it ([#142](https://github.com/ifdotpy/layr/issues/142)) ([584b0d9](https://github.com/ifdotpy/layr/commit/584b0d9fb9a733fba06a35424416adb64bc5afd3))
* **retest:** sweep only configured dirs and never compile ([#141](https://github.com/ifdotpy/layr/issues/141)) ([a38756d](https://github.com/ifdotpy/layr/commit/a38756dcbe6bc121da725298d85fd800af7d012a))
* **store:** Read the marker again before refusing a half-made store ([#144](https://github.com/ifdotpy/layr/issues/144)) ([fd8cb5b](https://github.com/ifdotpy/layr/commit/fd8cb5bcfd95218396634a035ba9cb5f9ba11429))

## [0.16.0](https://github.com/ifdotpy/layr/compare/v0.15.0...v0.16.0) (2026-11-02)


### ⚠ BREAKING CHANGES

* **store:** Upgrade an unversioned store with the same format on open ([#132](https://github.com/ifdotpy/layr/issues/132))

### Features

* **store:** Upgrade an unversioned store with the same format on open ([#132](https://github.com/ifdotpy/layr/issues/132)) ([07b710d](https://github.com/ifdotpy/layr/commit/07b710d59c038cdcc0032128ea75a7897e3274ac))


### Bug Fixes

* **git:** Delete a removed remote's tracking refs ([#138](https://github.com/ifdotpy/layr/issues/138)) ([81928b8](https://github.com/ifdotpy/layr/commit/81928b8b4a88ed89ad48ec87ea9f52bb7c473c6f))

## [0.15.0](https://github.com/ifdotpy/layr/compare/v0.14.2...v0.15.0) (2026-11-02)


### Features

* **merge:** add --caches-only to take a line's caches ([#133](https://github.com/ifdotpy/layr/issues/133)) ([a255309](https://github.com/ifdotpy/layr/commit/a255309476846cac8fdd556bdaf3226cd204b399))

## [0.14.2](https://github.com/ifdotpy/layr/compare/v0.14.1...v0.14.2) (2026-11-02)


### Bug Fixes

* **retest:** keep coverage profiles out of the source tree ([#129](https://github.com/ifdotpy/layr/issues/129)) ([4617c4d](https://github.com/ifdotpy/layr/commit/4617c4d9195c3b55802f858a318541d10e718f5f))

## [0.14.1](https://github.com/ifdotpy/layr/compare/v0.14.0...v0.14.1) (2026-11-02)


### Bug Fixes

* **init:** Read the source as the caller and write the store as root ([#128](https://github.com/ifdotpy/layr/issues/128)) ([2d7d575](https://github.com/ifdotpy/layr/commit/2d7d57522e57913b355855afad68be3f57c24a01))

## [0.14.0](https://github.com/ifdotpy/layr/compare/v0.13.1...v0.14.0) (2026-11-01)


### Features

* **save:** Name the files a save leaves out ([#123](https://github.com/ifdotpy/layr/issues/123)) ([9402906](https://github.com/ifdotpy/layr/commit/94029062978bb0c2165c549900392d8b83893166))


### Bug Fixes

* **daemon:** read the busy answer when the hello write fails ([#124](https://github.com/ifdotpy/layr/issues/124)) ([14fea72](https://github.com/ifdotpy/layr/commit/14fea722ef636ac2da9da3754823f3b0a99e498d))


### Performance

* **status:** Compare the live folder once for all overlap bases ([#125](https://github.com/ifdotpy/layr/issues/125)) ([9e105ed](https://github.com/ifdotpy/layr/commit/9e105ed992b6bd3355c64800ff75a8253a34de8e))

## [0.13.1](https://github.com/ifdotpy/layr/compare/v0.13.0...v0.13.1) (2026-11-01)


### Bug Fixes

* **db:** Rebuild derived tables in one transaction ([#122](https://github.com/ifdotpy/layr/issues/122)) ([ee03be1](https://github.com/ifdotpy/layr/commit/ee03be12490789a9d777dc67494bcbbb0211c6b9))
* Remove temporary data on failure paths ([#117](https://github.com/ifdotpy/layr/issues/117)) ([c6434f9](https://github.com/ifdotpy/layr/commit/c6434f94c78c529a162e82fa4da517b0c80eec76))


### Performance

* **status:** Cache overlap compares of saved states ([#118](https://github.com/ifdotpy/layr/issues/118)) ([2ee9c62](https://github.com/ifdotpy/layr/commit/2ee9c6204f13afb0ef75552bd3e888070f70c508))

## [0.13.0](https://github.com/ifdotpy/layr/compare/v0.12.0...v0.13.0) (2026-11-01)


### Features

* **gc:** Track state owners in shadow mode ([#115](https://github.com/ifdotpy/layr/issues/115)) ([82e1850](https://github.com/ifdotpy/layr/commit/82e18503e6dcc39597d6551c98fe7664762ae780))
* **retest:** sweep cargo targets to the live unit set ([#107](https://github.com/ifdotpy/layr/issues/107)) ([00ab356](https://github.com/ifdotpy/layr/commit/00ab356fcc17d2734bf986dfe174f14254155086))


### Bug Fixes

* **gc:** Evict states only with gc.evict on ([#119](https://github.com/ifdotpy/layr/issues/119)) ([ab23eee](https://github.com/ifdotpy/layr/commit/ab23eee92e1a39ad6eed7e8ea0b7457d0d4ebb32))
* **retest:** keep the project rustflags ([#114](https://github.com/ifdotpy/layr/issues/114)) ([50d223d](https://github.com/ifdotpy/layr/commit/50d223d518b3bbeedefb68132e3b24c10a515c0d))

## [0.12.0](https://github.com/ifdotpy/layr/compare/v0.11.0...v0.12.0) (2026-11-01)


### Features

* **gc:** Keep only states that cannot be fetched back ([#111](https://github.com/ifdotpy/layr/issues/111)) ([a7b7162](https://github.com/ifdotpy/layr/commit/a7b7162a2d3ed3df1bface4a9942523847ff30a3))

## [0.11.0](https://github.com/ifdotpy/layr/compare/v0.10.0...v0.11.0) (2026-11-01)


### ⚠ BREAKING CHANGES

* **gc:** run dedup only with --dedup ([#108](https://github.com/ifdotpy/layr/issues/108))

### Bug Fixes

* **gc:** run dedup only with --dedup ([#108](https://github.com/ifdotpy/layr/issues/108)) ([aed868e](https://github.com/ifdotpy/layr/commit/aed868ece9002f4d9e57082b8d798ca5a0142735))
* **save:** Keep cache folders out of new states ([#109](https://github.com/ifdotpy/layr/issues/109)) ([505bf32](https://github.com/ifdotpy/layr/commit/505bf3282ae56dbb2b0a732ced966c7c3911fa98))

## [0.10.0](https://github.com/ifdotpy/layr/compare/v0.9.3...v0.10.0) (2026-11-01)


### Features

* **btrfs:** Refuse stores that a root snapshot rollback would empty ([#105](https://github.com/ifdotpy/layr/issues/105)) ([00592a3](https://github.com/ifdotpy/layr/commit/00592a300941ded6895832903600983f19e1291c))
* **retest:** doctor flags absolute rerun-if-changed paths ([#102](https://github.com/ifdotpy/layr/issues/102)) ([021aba4](https://github.com/ifdotpy/layr/commit/021aba4364d90f6f81edffbe91d01d027a6e5b66))


### Bug Fixes

* **gc:** Drop automatic states that differ from their parent only in ignored files ([#104](https://github.com/ifdotpy/layr/issues/104)) ([b114949](https://github.com/ifdotpy/layr/commit/b114949686a30a9f8cca10beb9bff247cbfc6a74))
* **overlays:** Delete a line's cache overlay lines with it; no present-but-missing states ([#106](https://github.com/ifdotpy/layr/issues/106)) ([5e72027](https://github.com/ifdotpy/layr/commit/5e72027a6ce4dd719f36eab5d00aedcf87fc401f))

## [0.9.3](https://github.com/ifdotpy/layr/compare/v0.9.2...v0.9.3) (2026-11-01)


### Bug Fixes

* Keep staged, cache and xattr data safe; faster saves; line move ([#100](https://github.com/ifdotpy/layr/issues/100)) ([5278335](https://github.com/ifdotpy/layr/commit/5278335e96d2a31ae4a4cfb1f76691eec3b15c0a))

## [0.9.2](https://github.com/ifdotpy/layr/compare/v0.9.1...v0.9.2) (2026-10-31)


### Bug Fixes

* **retest:** link instrumented binaries like the plain build ([#98](https://github.com/ifdotpy/layr/issues/98)) ([10f3002](https://github.com/ifdotpy/layr/commit/10f30029da148f18b44335b1b1364644b756a5e5))

## [0.9.1](https://github.com/ifdotpy/layr/compare/v0.9.0...v0.9.1) (2026-10-31)


### Bug Fixes

* **fs:** Same change and cache rules on every backend, refuse Unicode name collisions ([#87](https://github.com/ifdotpy/layr/issues/87)) ([6fe5647](https://github.com/ifdotpy/layr/commit/6fe5647ac56db872ad26f40151a16e3531f0c6e2))


### Performance

* Less work under the store lock and fewer full walks ([#84](https://github.com/ifdotpy/layr/issues/84)) ([ee50ecc](https://github.com/ifdotpy/layr/commit/ee50eccfb19c0cd93f812df50a7b97b4dc84976c))

## [0.9.0](https://github.com/ifdotpy/layr/compare/v0.8.0...v0.9.0) (2026-10-31)


### Features

* **gc:** share identical cache data on APFS and btrfs ([#78](https://github.com/ifdotpy/layr/issues/78)) ([d366b8a](https://github.com/ifdotpy/layr/commit/d366b8aca8d618ce822558dec61e709dc864a384))
* **retest:** line-tables-only debuginfo and a stale artifact sweep ([#80](https://github.com/ifdotpy/layr/issues/80)) ([40e610e](https://github.com/ifdotpy/layr/commit/40e610e0ba2302ad15a983c3c99b308aaf369f76))
* **retest:** make test selection part of the layr CLI ([#82](https://github.com/ifdotpy/layr/issues/82)) ([93e8981](https://github.com/ifdotpy/layr/commit/93e89810b90a382a6c85936757dbd750f7390ba5))

## [0.8.0](https://github.com/ifdotpy/layr/compare/v0.7.0...v0.8.0) (2026-10-31)


### Features

* **du:** Show the disk space of lines and store parts; gc drops pushed automatic states ([#79](https://github.com/ifdotpy/layr/issues/79)) ([bfca40a](https://github.com/ifdotpy/layr/commit/bfca40a519441f9241607c9c305949872f46a5ef))
* **retest:** export a workspace dylib as an llvm-cov object ([#77](https://github.com/ifdotpy/layr/issues/77)) ([bd569c8](https://github.com/ifdotpy/layr/commit/bd569c8124bde0f12edd52bea048b7170a3313dc))

## [0.7.0](https://github.com/ifdotpy/layr/compare/v0.6.1...v0.7.0) (2026-10-31)


### Features

* **retest:** incremental compilation for the instrumented target ([#72](https://github.com/ifdotpy/layr/issues/72)) ([f6a5118](https://github.com/ifdotpy/layr/commit/f6a51182acf056b55d892bc785e5343350983b03))


### Bug Fixes

* **work:** Give written working files the current time ([#76](https://github.com/ifdotpy/layr/issues/76)) ([ca0865f](https://github.com/ifdotpy/layr/commit/ca0865fff04fb83eae1ee1f3b4bf0b626b2e8ff5))

## [0.6.1](https://github.com/ifdotpy/layr/compare/v0.6.0...v0.6.1) (2026-10-31)


### Bug Fixes

* **push:** Require the line names in --include-base ([#73](https://github.com/ifdotpy/layr/issues/73)) ([d15114c](https://github.com/ifdotpy/layr/commit/d15114c6940b6e90e5de49d16b3a8c2ebb462c1c))

## [0.6.0](https://github.com/ifdotpy/layr/compare/v0.5.2...v0.6.0) (2026-10-31)


### Features

* **lines:** Keep other lines' work out of new lines and pushes ([#70](https://github.com/ifdotpy/layr/issues/70)) ([901f850](https://github.com/ifdotpy/layr/commit/901f850d0c5b9e329c7feb0a7f76fff7d1f3cc35))

## [0.5.2](https://github.com/ifdotpy/layr/compare/v0.5.1...v0.5.2) (2026-10-30)


### Performance

* **lock:** Prepare clean, park, pick and undo before the store lock ([#69](https://github.com/ifdotpy/layr/issues/69)) ([720d3f5](https://github.com/ifdotpy/layr/commit/720d3f58c9c9d00b40acf20e9a6505679470d552))
* **merge:** Copy the caches of a merged line without the project lock ([#65](https://github.com/ifdotpy/layr/issues/65)) ([2e156eb](https://github.com/ifdotpy/layr/commit/2e156ebdd18d0eedc53277f41c9c8cbe6e3f82f5))
* **replay:** Merge the replayed states before the store lock ([#66](https://github.com/ifdotpy/layr/issues/66)) ([075c91d](https://github.com/ifdotpy/layr/commit/075c91d22a8e332adebb09f07bc2531f42ba8dac))

## [0.5.1](https://github.com/ifdotpy/layr/compare/v0.5.0...v0.5.1) (2026-10-30)


### Performance

* **push:** Check only new states for secrets before a git push ([#61](https://github.com/ifdotpy/layr/issues/61)) ([3dfec8e](https://github.com/ifdotpy/layr/commit/3dfec8ea81c6d9cd9f3a9b31abe516a2720c36ff))
* **save:** Copy only what changed since the previous save ([#63](https://github.com/ifdotpy/layr/issues/63)) ([515dd5f](https://github.com/ifdotpy/layr/commit/515dd5f26fefd43eba2f5af2d5186760c5221cc4))

## [0.5.0](https://github.com/ifdotpy/layr/compare/v0.4.0...v0.5.0) (2026-10-30)


### ⚠ BREAKING CHANGES

* **cli:** Remove the cache command group

### Features

* **cache:** Give caches to protected lines only through approved merges ([19f6e2e](https://github.com/ifdotpy/layr/commit/19f6e2ef3b0d1deb5f21346232c4017636fbb0b2))
* **cache:** Keep caches as folder overlays that lines inherit and merge ([8f98269](https://github.com/ifdotpy/layr/commit/8f982699f2bd592a6f10ca19346bca127379cf61))
* **cache:** Key caches by platform and lock files; fetch only the own platform ([c9277ad](https://github.com/ifdotpy/layr/commit/c9277ade0041c1f8d6dafbd5015256023effbb46))
* **cache:** Let trusted machines open caches from a store; push past pruned bases ([bc0de81](https://github.com/ifdotpy/layr/commit/bc0de81af9e00628b512f697823c3a2864538d5f))
* **checks:** Run creator-defined checks on isolated laptop runners and macOS ([655e503](https://github.com/ifdotpy/layr/commit/655e5039ff6caf3519b2a53fd8d262ca8b4ad7da))
* **cli:** Remove the cache command group ([ab90bfe](https://github.com/ifdotpy/layr/commit/ab90bfe8bdad6e898d211b1f60d88cf653e6019a))
* **cli:** Show the commit and build date in layr version ([de025da](https://github.com/ifdotpy/layr/commit/de025da2610d70c4c4f435d8a8803291c05cd49f))
* **cli:** Use the build identity in layr version ([6635a0c](https://github.com/ifdotpy/layr/commit/6635a0c8d870711220753bc59524a802927223de))
* **git:** Make the .git folder of a line read only for git ([71e1b93](https://github.com/ifdotpy/layr/commit/71e1b9315a042e10a00a413041af8bc4d16b2710))
* **git:** Refuse layr writes after git writes in a line ([62d0869](https://github.com/ifdotpy/layr/commit/62d08695394ebb23f755de2f9c30da33431dd170))
* **git:** Report progress of long Git imports and keep squash commits out of history ([e8878bb](https://github.com/ifdotpy/layr/commit/e8878bb80e3aedfdc7215cedbf1340fa6cf6455c))
* **merge:** Name the ready merge command in the protected-line refusal ([8f39659](https://github.com/ifdotpy/layr/commit/8f3965916505dfac084a680b762fa4d2daa32df7))
* **overlay:** Add overlay properties: history, quiet, merge union-theirs, gc ([39b3b47](https://github.com/ifdotpy/layr/commit/39b3b4736d6939716b0720cbb930192ab1f3c3ed))
* **remote:** Push each layer to its own remotes ([d9e71bf](https://github.com/ifdotpy/layr/commit/d9e71bf57bb676350fbc0dccdc4f1a759d63ee04))
* **retest:** Add layr-retest: run only the tests that a change can affect ([bf1e1a5](https://github.com/ifdotpy/layr/commit/bf1e1a5128ceb93cd1a84dcc7ef90db6b3e66d05))
* **retest:** export coverage while tests run, full run when a killed bin changes ([#56](https://github.com/ifdotpy/layr/issues/56)) ([671d03b](https://github.com/ifdotpy/layr/commit/671d03b156015206141673fef556edd26a04524e))
* **retest:** Move carried records to the lines of the new state ([5e9cb2e](https://github.com/ifdotpy/layr/commit/5e9cb2e4b2205e761fefbe77f1b101c8d0e3f1d6))
* **retest:** One profile folder per test, children included ([fb8e3f7](https://github.com/ifdotpy/layr/commit/fb8e3f7436776dd570a71f652576aab9332d39f6))
* **retest:** Records in a cache overlay, and dependency rules ([80e21e5](https://github.com/ifdotpy/layr/commit/80e21e5d683477b1b5df39a85871ec844ee24c5b))
* **retest:** Vitest, jest and pytest-testmon adapters ([864074b](https://github.com/ifdotpy/layr/commit/864074b3562dfa5e06f1fb56e966fb63f7375007))
* **runner:** Launch the isolated runner VM from a user LaunchAgent ([ac48b13](https://github.com/ifdotpy/layr/commit/ac48b13d1cbbcddad57c5ef979d99e5c1c8db86c))
* **store:** Guard local store formats and negotiate daemon compatibility ([21e0948](https://github.com/ifdotpy/layr/commit/21e09480ccf90713540f4c6d9e17a429fac35374))


### Bug Fixes

* **apfs:** Confine APFS filesystem operations and isolate operator-only tests ([cdaf1f0](https://github.com/ifdotpy/layr/commit/cdaf1f05f95840f1dd06e3d3fbaf304ad73d952a))
* **bootstrap:** Repair missing published tips and support paged machine bootstrap with legacy fallback ([2ce62a4](https://github.com/ifdotpy/layr/commit/2ce62a440db691ce1d6587345a6bc1f7223ede0f))
* **cache:** Apply cache retention in save --caches and line delete, without the daemon ([33215e6](https://github.com/ifdotpy/layr/commit/33215e6d2c3bfae382f9718769c60670c567837b))
* **cache:** Recover cache replacements only under the project lock ([8af2e40](https://github.com/ifdotpy/layr/commit/8af2e402629bc8796f1d799c8a2cfcd66aa91b9b))
* **cache:** Recover interrupted cache replacements and verify renamed directory identities ([26aae93](https://github.com/ifdotpy/layr/commit/26aae93beb4c2fc268f92da89494e1e255e90588))
* **cache:** Remove read-only cache directories after conversion ([e589938](https://github.com/ifdotpy/layr/commit/e5899383928113288e29c1d90e8ca9a0c3cea685))
* **cache:** Restore read-only cache modes around directory renames ([8d77ae9](https://github.com/ifdotpy/layr/commit/8d77ae91ab968312927f435e3bb0f36c858b9ea8))
* **cli:** Expose the existing help text to the early command check ([edd8792](https://github.com/ifdotpy/layr/commit/edd87926d7850b45357095d0dd206f0a7cefd6a7))
* **cli:** Handle command help and unknown commands before store access ([a5312a6](https://github.com/ifdotpy/layr/commit/a5312a6f498e1d0dd0993ef541c0bb3a9dde8359))
* **daemon:** Keep request failure context when daemon negotiation fails ([e129124](https://github.com/ifdotpy/layr/commit/e129124cc27fcdfc0528e2aceb97a35511fa5fc5))
* **gateway:** Open the machine slot before reading the paper slot through a gateway ([60c091a](https://github.com/ifdotpy/layr/commit/60c091ab6d49c528174451d2bcbf43926c5272c4))
* **git:** Detect damaged Git caches and rebuild exact history from durable records ([f56d9c1](https://github.com/ifdotpy/layr/commit/f56d9c140b81ed7f95430fdda04a18b7cf6b1043))
* **git:** Keep replacing a non-regular git HEAD in the line ([e779dba](https://github.com/ifdotpy/layr/commit/e779dbae97d13d9db2ba45d78be7fd0a20cb8023))
* **git:** Preserve standalone caller Git settings when applying patches ([35c5386](https://github.com/ifdotpy/layr/commit/35c5386aaa3a87607bb4b0474c2c84a50a509eb9))
* **git:** Sign export commits as git commit does ([1c63e3c](https://github.com/ifdotpy/layr/commit/1c63e3c65da097cfb3484be9e5130474c19f3de8))
* **git:** Skip the git HEAD guard when the head has no git commit ([ce4c496](https://github.com/ifdotpy/layr/commit/ce4c496189762b2f4ed4a406c124437779988bd9))
* **grep:** Preserve the grep short option that omits filenames ([28e535e](https://github.com/ifdotpy/layr/commit/28e535edffc07ce3bf834814906359710996634e))
* **identity:** Publish one machine identity under concurrent initialization ([e879f91](https://github.com/ifdotpy/layr/commit/e879f91408b87b7729ca627e86fc44ec9ff4eb1f))
* **lock:** Build the status preparation only on macOS ([af2cace](https://github.com/ifdotpy/layr/commit/af2cace0c0794b4546500fe6ff8344221bf3c000))
* **ls-files:** Explain a revision argument instead of printing nothing ([15e0a08](https://github.com/ifdotpy/layr/commit/15e0a0813c69fa1895f86969b3873130d73f9fc3))
* **merge:** Refuse a merge only over open conflict markers ([0ba22cc](https://github.com/ifdotpy/layr/commit/0ba22cca3ed1c471abb803c21d00668448acafbf))
* **merge:** Refuse merges over open conflicts and saves of conflict markers ([49daf3f](https://github.com/ifdotpy/layr/commit/49daf3f6f28d3157bf1114c1b3344a814f0966c0))
* Port Studio regression fixes to layr 0.4 ([b823f6a](https://github.com/ifdotpy/layr/commit/b823f6a5c2495e222bd7a5d13ad280d8bcd8a11c))
* **push:** Checkpoint and remove WAL sidecars without replaying stale journals ([379741e](https://github.com/ifdotpy/layr/commit/379741ee0f2e6a58819a9baec17b3d29b8ece926))
* **push:** Keep pending parts age-bound until a referencing tree publishes ([fbd8711](https://github.com/ifdotpy/layr/commit/fbd87117c0bbbfc634a3d42feda7d9f5f5f0eace))
* **push:** Persist active push hashes and authenticate pending parts on recovery ([b9abdcd](https://github.com/ifdotpy/layr/commit/b9abdcd02ac890ae0ddac0af11672ac2505f1f10))
* **push:** Preserve authenticated tree depth on cache misses and scale cache with payload ([c8f8a03](https://github.com/ifdotpy/layr/commit/c8f8a0350bfb0760b6c944f8ceba2092c936819f))
* **push:** Rebuild recovered push caches from authenticated remote trees ([13702ca](https://github.com/ifdotpy/layr/commit/13702cac3f2ce102077a99c4e8709b65c43ecfc0))
* **push:** Recover pushed tree cache depth after a lost index checkpoint ([9e6da39](https://github.com/ifdotpy/layr/commit/9e6da396d79010a5d7b6cfe827f50ee8aa922808))
* **push:** Track newly published attempts for parent hydration after cache eviction ([27a59c3](https://github.com/ifdotpy/layr/commit/27a59c34845fd098a12389000cdcdb9220807c8c))
* **remote:** Ignore vanished internal publication files during remote listing ([b6730cc](https://github.com/ifdotpy/layr/commit/b6730ccc97aad70e184efd14f069a7040e85dd7d))
* **runner:** Keep filesystem checks within prepared volumes and preserve fixture traversal ([9481ee5](https://github.com/ifdotpy/layr/commit/9481ee514b26e10f7ef10057339e933ca78b3871))
* **runner:** Keep Git configuration private inside automatic Mac checks ([2491ff5](https://github.com/ifdotpy/layr/commit/2491ff5fc39a1695cc7650f62e930cc0b6e4eacb))
* **runner:** Pace runner sync and keep transient grants outside daemon runtime ([22a3de7](https://github.com/ifdotpy/layr/commit/22a3de7b01a0d336c8c70043b53784d3d94d6c23))
* **runner:** Pass a private gateway token file path to Mac runner agents ([7761447](https://github.com/ifdotpy/layr/commit/7761447bfa93a14dfbc3a0599ce75476e5a67811))
* **runner:** Use prepared Git and an absolute test user switch command ([93c86e9](https://github.com/ifdotpy/layr/commit/93c86e93ec840e6891b9c415911a964caa41f314))
* **save:** Compare confirmed file changes when deciding a new auto state ([85be4e0](https://github.com/ifdotpy/layr/commit/85be4e017c6e3c89459acdd1442c78c69f570ed7))
* **save:** Make an unchanged save name the existing state ([58cce58](https://github.com/ifdotpy/layr/commit/58cce58d0b70ae5b21562fede19916b57fb052ee))
* **save:** Treat unchanged empty files as unchanged in a save ([1766b66](https://github.com/ifdotpy/layr/commit/1766b662fa5b6bb6b618b8fe29bcf7e413548c55))
* **status:** Stop status from holding the project lock and spending minutes in radar ([2b2b56e](https://github.com/ifdotpy/layr/commit/2b2b56e143c21d870dae7f0c098789abfa88cf8f))
* **store:** Create store paper keys only on a confirmed private terminal ([d45fcfc](https://github.com/ifdotpy/layr/commit/d45fcfc59b80aca389a3e668f13e78e993151b32))
* **store:** Preserve full imported Git history across encrypted stores ([fca30ff](https://github.com/ifdotpy/layr/commit/fca30ff92f781be9ab15e1594c2decdcf7031097))
* **store:** Resolve the store root once so links above it work ([98422a6](https://github.com/ifdotpy/layr/commit/98422a64b8e3020302f8f2ffebce3a772b0a1c6a))
* **store:** Wait for a concurrent initial store marker before legacy checks ([464c414](https://github.com/ifdotpy/layr/commit/464c414b7609cbf9b0ea784da92d907152bd5db8))


### Performance

* **apfs:** Clone a tree with nested layers at once on APFS ([e9bb63f](https://github.com/ifdotpy/layr/commit/e9bb63f5d16ac2dcdea13f18576ccbad1ed7981f))
* **gateway:** Page large gateway listings and limit incremental pushes to new state prefixes ([1740dcf](https://github.com/ifdotpy/layr/commit/1740dcf9f38ed18b636ac6e4382ad8fa747fb479))
* **git:** Avoid per-object filesystem flushes when rebuilding Git cache ([3b215cf](https://github.com/ifdotpy/layr/commit/3b215cfda1e0e72ab5d953d6ded389c82b664842))
* **git:** Build imported states from the parent state and the commit's changes ([2b0b38c](https://github.com/ifdotpy/layr/commit/2b0b38cc5685b32c258f530d45d7c4a9a600ad78))
* **git:** Hash only Git objects read by a bridge operation ([d1df6fb](https://github.com/ifdotpy/layr/commit/d1df6fb88b78f90e6a15ebcf53e524b110885fd7))
* **git:** Verify only ancestor objects for Git path queries and record validation evidence ([8bade8d](https://github.com/ifdotpy/layr/commit/8bade8d23903513284f857174192da55e2554e6a))
* **lock:** Copy caches before the store lock in save --caches on APFS ([50d9668](https://github.com/ifdotpy/layr/commit/50d9668c1f3a25762d8cb5e47498e837e8283023))
* **lock:** Copy only the named paths for a restore of the working folder ([6c833ec](https://github.com/ifdotpy/layr/commit/6c833ecdf4098bd440827ab512e2d4f1d59b21fd))
* **lock:** Delete trees after the last store lock; log slow lock holds ([dd29bf4](https://github.com/ifdotpy/layr/commit/dd29bf49510b2d82ef6ebab362a58eb55a611e06))
* **lock:** Merge and reset --hard before the store lock ([4407320](https://github.com/ifdotpy/layr/commit/440732059f86156391cc4dd0d50809d8eff6c7f1))
* **lock:** Move the remaining slow deletions of gc and undo out of the store lock ([6000c8d](https://github.com/ifdotpy/layr/commit/6000c8dbb7e91ba5a81066c265e18cf8932a90c9))
* **lock:** Push to git remotes without the store lock ([8e03b1c](https://github.com/ifdotpy/layr/commit/8e03b1ca9f411d401db7fd91154e5e2347f1a07c))
* **lock:** Read the working folder for add before the store lock ([6d85fd1](https://github.com/ifdotpy/layr/commit/6d85fd1eb771643ea58adfef65d4df227676ff26))
* **lock:** Stage the files of save -a with the read of add, before the lock ([8eb0c5a](https://github.com/ifdotpy/layr/commit/8eb0c5a95137da6631beec81b239b8dacb629a44))
* **lock:** Write the automatic state before the store lock; base the after state on it ([62fec4b](https://github.com/ifdotpy/layr/commit/62fec4b28c1a018ff9cba6163128ec2340e2e7ae))
* **push:** Bound local push cache with compressed content-addressed subtrees ([08d081d](https://github.com/ifdotpy/layr/commit/08d081d68f11f86c0c84cb0774d7929b25536139))
* **push:** Group push progress in a recoverable WAL without per-state fsyncs ([3f768e3](https://github.com/ifdotpy/layr/commit/3f768e3ed8d19a9cf5fe1bc9c886025cf697c954))
* **push:** Keep secret checks and parent hydration bounded for incremental store pushes ([73ad990](https://github.com/ifdotpy/layr/commit/73ad990f8b77a6206179a3644aab8533d5898b7d))
* **retest:** Exit before the build when nothing can change, cheaper status, opt-in cache save ([#53](https://github.com/ifdotpy/layr/issues/53)) ([1abb0b7](https://github.com/ifdotpy/layr/commit/1abb0b7f9cfa6f53b404a451b9ee4ca7f90d9e52))
* **retest:** Faster coverage export ([#50](https://github.com/ifdotpy/layr/issues/50)) ([c5acf77](https://github.com/ifdotpy/layr/commit/c5acf773319870cb89882e3f15db5cf7e175e70a))
* **runner:** Read the prepared Mac Cargo registry without per-run copies ([d1ff0ce](https://github.com/ifdotpy/layr/commit/d1ff0ce093547e879f93c7fb178d5f265ef5428b))
* **scan:** Keep content scans fast with hard links and leave ignored files out of the radar ([1edb179](https://github.com/ifdotpy/layr/commit/1edb1791952885c3a6ec68b60de621f9f983ffc2))
* **store:** Reuse parent trees and encode store metadata without generic JSON copies ([bdf6529](https://github.com/ifdotpy/layr/commit/bdf65290110a50bdfdecda0ef2d7a3d7fa764324))
* **store:** Scale store transfers with bounded caches and parent snapshots ([729da5d](https://github.com/ifdotpy/layr/commit/729da5d92b0ca5ee97e6a1a06b5f0d4eb81661b8))
* **store:** Use exact typed canonical tree encoding on store reads and writes ([ce45204](https://github.com/ifdotpy/layr/commit/ce452040dc37704cd22dd0ed0ea770d2e7cb8ece))
