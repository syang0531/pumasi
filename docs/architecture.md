# Architecture

This document records how the cluster is built and why: the private
cluster of phase 1, the invited providers, receipts, ledger and
result checks of phase 2, the microVM executor of phase 3, the
releases, OS services and signed agent upgrades of phase 4, the
Windows support of phase 5, the Mac support and availability policy of
phase 6, the benchmarks and compute units of phase 7, the cluster
file store of phase 8, the GPUs and microVM devices of phase 9, the
cluster management of phase 10, the monitoring of phase 11, the web
dashboard of phase 12, the control plane replicas of phase 13 and the
WebGPU executor of phase 14. The
product-level research and the decisions behind it (dual executor, fiat-only
billing, honest confidentiality tiers) live in the research doc shared with
the project; this file covers the code.

## Crates

| Crate | Role |
| --- | --- |
| `pumasi-proto` | Job spec (`job.toml`), wire messages, framing, tickets, endpoint helpers, receipts (signing and verification), price list and policy, the OCI registry client, and `blobs.rs` (iroh-blobs helpers: collections from files and back, resumable push and fetch). No business logic. |
| `pumasi-guest` | `pumasi-guest`, the init process inside every microVM (a static musl binary), and the disk protocol the agent shares with it. |
| `pumasi-agent` | `WasmExecutor` (Wasmtime sandbox, deterministic mode), `DockerExecutor` (Docker CLI), `NodeStore` (the node's file store cache), `MicrovmExecutor` (ext4 formatter, Firecracker/QEMU/Virtualization.framework), `availability` (power, idle and hours policy), `webgpu` (WebGPU adapters and the `pumasi_webgpu` host API), `platform` (sparse files, Windows Job Objects, the WHPX check) and the `Agent` session loop, which signs usage. |
| `pumasi-cluster` | `State` (membership, queue, scheduler), `ledger.rs` (accounts, holds), `check.rs` (result checks), `datasets.rs` (datasets, quotas, secrets, storage billing), `files.rs` (the blob store, its access rules and tags), `transfer.rs` (the CLI's uploads and downloads), `Store` (redb), `Cluster` (iroh server), `AdminClient`. |
| `pumasi-dashboard` | The web dashboard and JSON API behind `pumasi ui` (axum, maud templates, vendored htmx): one admin connection to the control plane, browser sessions holding a ticket each, pages, downloads as zip, live task output as server-sent events. |
| `pumasi-cli` | The `pumasi` binary. Thin: parses args, calls the crates above, prints. `service.rs` installs the agent as an OS service, `upgrade.rs` drives rollouts. |

The marketplace hub, Madang (마당), is not in this repository; it is a
separate, closed-source service in the private `madang` repository. The agent and control plane stay Apache-2.0.

## Networking

Every process is an iroh endpoint with a persistent ed25519 key
(`secret.key` in its state directory). Connections are QUIC, end-to-end
encrypted and mutually authenticated by key, with hole punching and relay
fallback in `public` mode. `local` mode disables relays and address lookup
for LANs and tests.

The relays are n0's public ones unless the control plane runs with
`--relay URL` (an iroh-relay server). Its address, and so every ticket,
then names that relay; `custom_relays` in `pumasi-proto` picks the non-n0
relays out of a ticket, and agents, admin clients (the CLI, `pumasi ui`)
and replicas bind with them as their own relay map. Dialing works through
any relay a peer's address names, so only the control plane needs the
option.

Three ALPNs:

- `pumasi/agent/0`: the agent dials the control plane and opens one
  bidirectional stream. Handshake: `AgentHello` -> `HelloReply` (which tells
  the node its role and account). Then the
  control plane sends `ToAgent::{Assign, Cancel, Upgrade}` and the agent
  sends `FromAgent::{Heartbeat, Done, UpgradeFailed}`. Further streams the
  agent opens on the same connection each carry one `FetchRequest` (a
  chunk of a release binary) and its `FetchReply`. Agents always dial out,
  so they work from behind NAT without port forwarding.
- `pumasi/admin/0`: one `AdminRequest` / `AdminResponse` per stream, each
  request carrying the admin secret.
- `/iroh-bytes/4` (iroh-blobs): the file store, served by the control
  plane and, read-only, by every agent of protocol 8 for its cache (see
  phase 8 below).

Frames are a 4-byte big-endian length plus a postcard body, capped at 64 MiB.

### Tickets

A ticket is `prefix + base32(postcard({cluster EndpointAddr, secret}))`.
`pumasijoin...` admits a new node; `pumasiadmin...` grants admin access
(or, since phase 10, the role of an access ticket). Join
tokens have an expiry and an optional use count, are stored in redb, and are
compared in constant time. After a node joins, its endpoint id is a member
and reconnects need no secret.

## Scheduling

- Tasks enter a queue ordered by job priority, first in, first out within
  a priority (phase 10). Retried tasks go to the front of their priority.
  Check runs (below) share the queue.
- `schedule()` runs after every event (submit, connect, disconnect, report,
  tick, deposit, availability change). A node is eligible for a task when
  it is online, not suspended, not paused by its availability policy, has a
  free slot, enough memory, at least the job's vCPUs (image jobs; a WASM
  task needs one), and the job's executor among
  the executors the cluster allows it (provider machines: WASM and microVM,
  plus Docker only with an invite that allows it). A node of another account than the
  job's is eligible only while that account's balance is positive. Among
  eligible nodes, the job account's own machines come first (they cost
  nothing), then the most free slots. A docker job waits in the queue while
  no docker-capable node is online.
- Content blobs (the WASM module, and the postcard bundle of a job's shared
  input files) are sent with the first assignment per connection and cached
  by BLAKE3 hash on the agent; later assignments carry only the hash. The
  agent handles assignments in message order so a later hash-only assignment
  always finds its blob. Per-task files travel with each assignment.
- Each placement increments `attempts`, and `TaskRef` carries it, so a late
  report from a node that was already presumed dead is ignored.

### Failure handling

| Event | Effect |
| --- | --- |
| Connection closes | Node offline; its running tasks requeue. |
| No message for `node_timeout` (10 s) | Same as above; the session is killed. |
| Task runs past `timeout + 30 s` | Cancel sent; task requeued elsewhere. |
| Task attempts reach `max_attempts` | Task fails with the reason. |
| Trap, non-zero exit, out of fuel or memory, timeout | Task fails, no retry. |
| Control plane restarts | Running tasks become pending; agents reconnect with backoff. |

## Executors

A job names one executor; everything around it (job file, scheduling, files,
reports, CLI) is shared. All executors see the same file layout: the job's
shared files plus the task's own files read-only at `/input`, and an empty
writable `/output` whose contents (capped at 32 MiB) are returned in the
report and stored with the task.

### WASM

`WasmExecutor` wraps one Wasmtime `Engine` configured with fuel metering,
epoch interruption and NaN canonicalization. Each task gets a fresh `Store`:

- WASI preview 1 with args, env, stdin and two preopened directories:
  `/input` (read-only rights) and `/output`, both backed by a per-task
  temporary directory. No sockets.
- Memory cap via `StoreLimits` (trap on growth failure).
- Fuel budget: reported back as `fuel_used`, a hardware-independent work
  measure; WASM runs are priced by it and checks compare it.
- Wall-clock cap and cancellation via a 10 ms epoch ticker and an epoch
  deadline callback.
- stdout/stderr captured in memory, 4 MiB each.

NaN canonicalization plus deterministic mode (below) is what makes
BOINC-style redundant execution possible: run a sample of tasks again on
another node and compare the results.

### Docker

`DockerExecutor` drives the Docker CLI (or a compatible one such as Podman
via `--docker-bin`). It is enabled only when the agent is started with
`--allow-docker` and the daemon answers with Linux containers (Docker
Desktop in Windows-containers mode is refused with a hint); the node then
advertises `executors = [wasm, docker]`. Per task:

1. Pull the image if missing (serialized per agent, retried with backoff).
2. `docker create` with `--network none` (unless the job sets
   `network = true`), `--memory`/`--memory-swap`, `--cpus`, `--pids-limit`,
   `--security-opt no-new-privileges`, `--init`, a `pumasi.agent` label, and
   no bind mounts, with one exception: NVIDIA tasks that ask for
   `graphics` on an agent with `--docker-wsl-libs` (the default on
   Windows) get `--volume /usr/lib/wsl:/usr/lib/wsl:ro` (see
   [GPU drawing](#gpu-drawing)).
3. `docker cp - <name>:/` streams a tar built in memory: `/input` with the
   job's and the task's files, and an empty `/output` (mode 0777, so any
   image user can write it).
4. `docker start -a -i` with stdin, under the task's wall-clock limit;
   cancellation or timeout kills the container.
5. `docker cp <name>:/output -` streams `/output` back as a tar, read in
   memory up to twice the output cap and parsed like the microVM output
   disk (regular files only, `validate_rel_path`, capped); inspect for
   OOM; `docker rm -f` (also on drop, and stale labeled containers are
   removed at agent start).

Streaming tars instead of mounting or copying directories keeps host paths
out of the container and off the host (no Windows path translation, no
long-path or symlink trouble on NTFS) and works the same with remote
daemons and Docker Desktop. Containers share the host
kernel, so this executor is for machines and people the owner trusts; the
microVM executor runs the same images with VM isolation.

### MicroVM

`MicrovmExecutor` runs docker-style jobs (`executor = "microvm"`, same
`DockerSpec`) with one VM per task. It is enabled with `--allow-microvm`
once `pumasi vm setup` has installed a pinned Firecracker CI guest kernel
(Linux 6.1: virtio-mmio, ext4, overlayfs, initramfs), Firecracker on Linux
or QEMU on Windows, and the guest init (release binaries embed it). Backends:

| Backend | Where | Notes |
| --- | --- | --- |
| Firecracker | Linux with `/dev/kvm` | default when installed; `--no-api --config-file`, its own seccomp filters |
| QEMU | Linux, macOS, Windows | `-M microvm,pic=off,pit=off` on x86_64 (the guest kernel never programs the legacy 8259, so a PIT tick would arrive as vector 0; HVF keeps the PIT to calibrate the TSC), `-M virt` on ARM64 (`gic-version=3` on Windows, a virtio console `hvc0`: the pinned Arm kernels have no PL011 driver); KVM, HVF or WHPX when available, else TCG (slow; adds `tsc_early_khz` so boot never stalls calibrating the TSC) |
| vz | macOS 11+ | Apple's Virtualization.framework in a signed helper process; the default on macOS (phase 6, below) |

Nothing crosses the VM boundary except virtio block devices, which the
guest identifies by content (VMMs attach them in different orders):

| Disk | Contents | Mode |
| --- | --- | --- |
| base | the image root filesystem, ext4 labeled `pumasi-base` | read-only, shared by every task of the image |
| scratch | empty ext4 labeled `pumasi-scratch`, 10 GiB sparse | read-write, one per task |
| input | tar: role entry, `spec.json` (argv, env, workdir, user), `stdin`, `input/...` | read-only |
| output | starts with a marker; the guest overwrites it with a tar: `stdout`, `stderr`, `output/...`, `result.json` | read-write |
| layers | tar of the image's layer blobs (build mode only) | read-only |

Per image, once: the agent resolves the reference with its own OCI
distribution client (anonymous bearer tokens, manifest lists resolved to
`linux/<arch>`, every manifest, config and layer checked against its
SHA-256), makes an empty sparse ext4 (`mkfs.ext4`, no journal), and boots a
*build* VM. The guest unpacks each layer (gzip, zstd or plain tar) in a
child chrooted into the new filesystem, so absolute symlinks resolve inside
it, honoring OCI whiteouts and opaque directories and keeping ownership and
modes. The host never unpacks image tarballs. The disk is cached under
`<vm dir>/images/<digest>/` with the image config; `refs/` maps the
reference to the digest, so a cached image is used without contacting the
registry (like `docker run`).

Disks are sparse files. The ext4 ones come from a built-in formatter
(`microvm/ext4.rs`) rather than `mkfs.ext4`, which Windows lacks and macOS
has only through Homebrew: 4 KiB blocks, 32768-block groups each with its
own bitmaps and inode table, `sparse_super` backups, `filetype`,
`extents`, `ext_attr`, `large_file`, `dir_nlink` and `extra_isize` with
256-byte inodes, no journal and no checksums. Only metadata is written
(zeroed inode tables are valid without `uninit_bg`), so a 10 GiB scratch
disk costs a few hundred KiB. Unit tests run `e2fsck -fn` on it, before
and after `debugfs` writes files; CI boots it with every backend.

Per task: the guest mounts base read-only and scratch, stacks an overlay
(upper on scratch) as the new root, copies `/input`, makes `/output` owned
by the task user, mounts `proc`, `sys` (read-only), `devtmpfs`, `devpts`,
`/dev/shm`, writes `/etc/hosts` and `/etc/hostname`, brings up loopback,
resolves the image's `User` against its `/etc/passwd` and `/etc/group`, and
forks the command (entrypoint + job command and task args, or the image's
`Cmd`) with stdout and stderr going to files on scratch, outside the
container's view. PID 1 reaps everything, kills what is left when the
command exits, detects the OOM killer through `/proc/vmstat`, writes the
output disk (capped like the other executors) and reboots, which ends the
VMM. The host kills the VMM at the deadline or on cancellation, then reads
the output disk as data: entries are checked with `validate_rel_path` and
only kept in memory.

Outcomes map like Docker's: exit code as is, death by signal N as exit
`128 + N`, OOM as a trap "out of memory". The VM gets the task's memory
limit plus 96 MiB for the kernel, and `ceil(cpus)` vCPUs. There is no
network device at all, so `network = true` and `gpus` are rejected for
microvm jobs at submission.

### Deterministic mode

With `deterministic = true` (the default for WASM jobs) the assignment
carries a seed, `blake3("pumasi/seed/v1" || job || index)`, the same for
every run of a task. The executor then replaces the WASI clocks with a
virtual clock (starts at 2000-01-01, advances 1 ms per read, so "wait N
seconds" loops still end) and seeds the secure and insecure random sources
from the seed. Together with NaN canonicalization this makes the stdout,
output files, exit status and fuel of an honest run identical on every
machine, which is what checks compare. The job opts out with
`deterministic = false`; its provider runs are then not checked.

## Phase 2: other people's machines

### Roles and invites

A member is either `Owner` (one of the cluster owner's machines, admitted
with `pumasi token`) or `Provider` (someone else's, admitted with
`pumasi invite <account>`). An invite is a join token whose record carries
`Invite { account, allow_docker }`; the role and account are fixed when the
node first joins and kept in its member record. `owner` is the owner's
account and cannot be handed out.

| | Owner machine | Provider machine |
| --- | --- | --- |
| Executors | whatever it offers | WASM, microVM if the agent passes `--allow-microvm`; Docker only if the invite allowed it and the agent passes `--allow-docker` |
| Results | trusted, settle checks | sampled for checks, never settle one |
| Paid | no (same account as the owner's jobs) | yes, held then released |
| Suspended | never | after `max_strikes` failed checks |

Jobs carry an account (`owner` unless `pumasi run --account` says
otherwise). A run on a machine of the job's own account is free and
unchecked.

### Usage receipts

After a run the agent builds `Usage { cluster key, node key, task ref
(job, index, attempt, check), executor, outcome, fuel, wall ms, memory
limit, peak memory (WASM), cpu limit, result digest, finished }` and signs
`"pumasi/receipt/node/v1\0" || postcard(usage)` with its endpoint key. The
result digest is BLAKE3 over the outcome, stdout and output files (sorted by
path), length-prefixed. stderr is left out because the agent appends notes.

The control plane rejects a report unless the signature verifies, the keys
are this node's and its own, the task ref is the run it placed, the digest
matches the stdout and files it received, and the numbers match the report
and the job's limits. A rejected report counts as a strike and the run is
requeued. Otherwise it adds `Billing { consumer, provider, billed wall ms,
cpu score, exact µCU, amount (mCU), check, recorded }` and countersigns
`"pumasi/receipt/cluster/v2\0" || postcard(usage, node sig, billing)`.
`billed wall ms` is the node's figure capped by how long the control plane
saw the run, so a node cannot inflate time; `cpu score` is the score the
run was billed at (see "Benchmarks and the CPU score"). Receipts are stored
in the `receipts` table keyed by run and exported by `pumasi receipts
--export` as JSON rows with readable fields plus a `pumasicureceipt...`
blob; `pumasi verify-receipts` checks both signatures and that the readable
fields match the blob. Phase 2 credit receipts (`pumasireceipt...`, domain
v1) are converted when the database is migrated, see "Persistence".

### Compute units and the ledger

Everything inside a cluster is priced in compute units (CU). One CU is one
reference vCPU (score 1000, see below) busy for an hour. The engine knows
nothing about money; a hub may later sell CU, but nothing here converts
them back.

Rates are integer micro-CU (`CuRates`, set with `pumasi prices set`):

- CPU: always 1 CU per reference vCPU-hour, so it is not a setting.
- `memory_gib_hour`: 250 000 µCU (0.25 CU) per GiB of the memory limit per
  reference hour, so 1 vCPU with 2 GiB costs 1.5 CU an hour and with 4 GiB
  2 CU.
- `storage_gib_month` (0.5 CU) and `egress_gib` (0.1 CU): stored in the
  policy now and charged once the file store (phase 8) meters them.

A run's reference time, in nanoseconds, is what it would have taken on the
reference vCPU:

- WASM: `fuel / REFERENCE_FUEL_PER_SEC`. Fuel is hardware independent and a
  check run reproduces it, so slow machines are paid the same for the same
  work and a provider cannot pad it unnoticed.
- Docker and microVM: `billed wall × cpu score / 1000`. A node twice as fast
  as the reference finishes in half the time and earns the same. Wall time
  starts at boot; the first pull of an image is not billed.

The charge is `vCPUs × reference hours` CU plus `memory limit GiB ×
reference hours × memory_gib_hour`, where vCPUs are the Docker CPU limit in
thousandths (one when unset), the microVM's whole vCPUs (`cpus` rounded up),
or one for WASM. `CuRates::charge` returns the exact amount in µCU, which
goes on the receipt. The ledger keeps integer milli-CU: each
(consumer, provider) pair has a `carry` of the sub-milli remainder, so many
tiny runs add up to what one long run would cost instead of rounding to
zero each time.

Every receipt with a non-zero amount writes, in one redb transaction with
the receipt and the carry: the consumer's `Charge` (balance down), the
provider's `Hold` (held up) and a hold record that releases at `recorded +
hold_secs`. The ticker releases due holds (`Release`: held down, balance up)
unless the task is still being checked. A rejected run's hold is
`Forfeit`ed and the consumer gets a `Refund`. Balances can go slightly past
the floor: the balance check happens at placement, and runs already placed
are charged when they finish.

`Policy::ledger` picks how accounts get CU:

- `Prepaid` (default): the owner grants CU with `pumasi cu add` (`Deposit`)
  and takes them out with `Payout`; an account needs a positive balance to
  use other accounts' machines.
- `Mutual { credit_limit }`: money-free pooling (품앗이). Nobody grants CU;
  lending a machine earns them and using others' machines spends them, and
  a balance may go down to `-credit_limit`. Deposits and payouts are
  refused, so balances add up to zero (plus whatever was granted before the
  switch).

### Benchmarks and the CPU score

Each agent measures itself when it starts (unless `perf.json` in its data
directory is younger than a day and of the current `BENCH_VERSION`) and
again every day while idle (`--bench-interval`, `--no-benchmark` turns it
off), and on `pumasi node <id> --rebenchmark`. `pumasi bench` runs the same
measurements locally.

- CPU: a seeded integer kernel (`perf::KERNEL_WAT`: 64-bit multiply, rotate,
  xor and a 4 KiB table) runs in Wasmtime with fuel on, as tasks do, first
  on one thread and then on every offered CPU. The score is iterations per
  second relative to `REFERENCE_ITERS_PER_SEC` (150 M, one hardware thread
  of a 2.5 GHz Skylake-class server core), bounded to 100..5000 for
  billing. A vCPU's score is `min(multi / threads, single)`, so SMT and
  thermal limits count.
- Memory: copy bandwidth over 256 MiB.
- Disk, under the agent's work directory, fio-style with the page cache
  bypassed (O_DIRECT, F_NOCACHE, `FILE_FLAG_NO_BUFFERING`): sequential write
  and read in 1 MiB blocks, 4 KiB random reads at queue depth 1 (p50 and
  p99 latency) and 8 (IOPS). Without direct I/O the class is `unknown`;
  otherwise a p50 of 1.5 ms or more is `hdd`, 700 MB/s sequential or more
  is `nvme`, and the rest `ssd`. The OS's rotational flag is recorded
  beside it.
- SMART: health, wear (percentage used or remaining life), power-on hours
  and media errors from `smartctl -j -a` when installed and permitted.

The profile is signed with the node key (`"pumasi/perf/node/v1\0" ||
postcard(profile)`) and sent as `FromAgent::Perf`; the control plane keeps
it on the member. The round-trip time of each node's selected iroh path,
and whether it is relayed, is read on every heartbeat. `pumasi status`
shows score, disk class and RTT; `pumasi node <id>` the whole profile.

A profile is only a claim, so the control plane times it: when an untrusted
node's profile arrives (or its WASM runs go much slower than its score
says) and the node is idle, it sends `ToAgent::Benchmark { nonce, seed,
iters }` with iterations sized for half a second at the claimed
single-thread score, and no tasks are placed there meanwhile. The agent
runs the kernel and answers with the result; the control plane takes the
elapsed time minus the RTT, recomputes the answer natively
(`perf::kernel_native`) and records `PerfCheck { claimed, measured,
correct, attempts }`. Billing then uses the profile's score capped at
1.25 × the best timing of that claim; a wrong answer bills at the minimum
and counts as a strike. A claim more than twice the timed score is timed
again (at least 5 s later, in case the machine was just busy with its
owner's work) and struck if it still is. Until a node has
been timed, a profile above the reference is billed at 1000. A node with
no profile (older agent or benchmarks off) is billed at 1000. Owner nodes
are trusted and billed at their own score.

### Result checks

When a provider run of a deterministic WASM task finishes with a
reproducible outcome (exit, out of fuel, trap; not timeout or agent error),
the control plane samples it with the node's rate: 0 if checks are off,
1000‰ after any strike, at least 500‰ until the node has passed 10 checks,
else `verify_permille` (default 100‰). A sampled task becomes `Verifying`
and a check run is queued. It goes to a node of a different account than
every earlier run, a trusted (owner) node when one is free.

Runs agree when their digests match and, between equal agent versions,
their fuel matches. A trusted run settles the check. Otherwise two agreeing
untrusted runs settle it, two disagreeing ones call for a third, and three
without a majority make the check inconclusive (task failed, every
untrusted hold refunded, no strikes since nobody can be blamed). Runs that
disagree with the accepted one are forfeited and struck; agreeing provider
runs count as passed checks. If a check run's result wins, it replaces the
task's output. Check runs are billed like any run. A check whose runs keep
failing, or whose job is cancelled, is skipped and the first result kept.

Cheating is caught statistically, not prevented: with rate p a provider
that fakes n results escapes with probability (1-p)^n, and the hold period
keeps its earnings reclaimable meanwhile.

## Phase 4: distribution and upgrades

### Upgrading to a published release (1.3)

`AdminOp::UpgradeToLatest` (`pumasi upgrade latest`, the dashboard's
Upgrade button, `POST /api/v1/upgrade`) runs on the leader in the
background and reports through `AdminOp::LatestRelease`
(`LatestReleaseView`: the newest tag, the control plane's version and a
`FetchState`). It resolves the tag from the redirect of
`<release source>/latest` (default
`https://github.com/syang0531/pumasi/releases`), reads
`download/<tag>/SHA256SUMS` (at most 64 KiB), and for every platform of a
member not already on that version or newer downloads
`download/<tag>/pumasi-<os>-<arch>[.exe]` (at most 256 MiB, 20 minutes).
A binary is used only if its SHA-256 matches `SHA256SUMS`, its executable
header names that platform and its build marker carries the tag's
version; it then goes into the release store and `start_rollout` signs it
as for `pumasi upgrade rollout`, so agents still check the cluster's
signature, size and hash. A binary already in the store under that hash
is not downloaded again. The tag is checked before it goes into a URL
(letters, digits, `.-_+`).

The control plane and `pumasi ui` remember the path they started from and
`stat` it every 30 seconds (`crates/cli/src/follow.rs`). When a binary
whose build marker is newer appears there (the local agent's upgrade or
the install script) and it answers `--version`, `pumasi ui` restarts at
once and the control plane restarts once `Cluster::rollout_settled` (no
download running, no node waiting, draining or upgrading), the same way
the agent does: `exec` on Unix, exit code 75 under the Windows service
manager.

### Node names (1.3)

`AdminOp::RenameNode` stores `node id -> (admin's name, reported name)`
under `meta.node_names` and puts the admin's name into the member's and
the live node's `NodeInfo` whenever the agent's hello arrives
(`State::apply_node_name`), so every view, event, metric and the built-in
`name` label use it. Names given by an admin are unique; `resolve_node`
(name first, then id prefix) is used by `RemoveNode` too.

### Release builds

`.github/workflows/release.yml` runs on a `v*` tag. It builds `pumasi-cli`
in release mode for six targets: `x86_64`/`aarch64-unknown-linux-gnu`
with cargo-zigbuild against glibc 2.28 (one binary for every distribution
since 2018; until phase 14 these were static musl binaries, but a static
binary cannot `dlopen` the GPU drivers, Vulkan's loader, NVML or CUDA, so
WebGPU and NVIDIA detection never worked in them; the release checks that
no symbol newer than 2.28 is linked and that the binary finds lavapipe),
`x86_64`/`aarch64-apple-darwin` with `MACOSX_DEPLOYMENT_TARGET=10.15` (Apple Silicon builds start at 11.0), and
`x86_64`/`aarch64-pc-windows-msvc`. Assets are raw binaries named
`pumasi-<os>-<arch>[.exe]` (what `pumasi upgrade rollout` takes as is),
`SHA256SUMS`, `install.sh` and `install.ps1`. With a public repository the
job also attests build provenance (`actions/attest-build-provenance`);
GitHub offers attestations for private repositories only on Enterprise
Cloud, so the step is skipped while the repository is private. Pull
requests that touch the release files run the six builds without
publishing.

The version comes from the tag (`PUMASI_VERSION`, read by
`crates/proto/build.rs`); other builds use the crate version, plus
`+<PUMASI_BUILD_ID>` when set. Every binary carries the marker
`pumasi-build-info:v=<version>;p=<protocol>;` (`pumasi_proto::BUILD_INFO`),
so a rollout can read the version and protocol of a binary for another OS
without running it. The platform comes from the executable header (ELF,
Mach-O or PE machine field).

### Services

`pumasi service install` writes a service that runs
`pumasi --home <home> agent start <options>` and starts it:

| OS | System (root) | User |
| --- | --- | --- |
| Linux | `/etc/systemd/system/pumasi-agent.service`, `WantedBy=multi-user.target` | `~/.config/systemd/user/`, plus `loginctl enable-linger` |
| macOS | `/Library/LaunchDaemons/pumasi.agent.plist` in the `system` domain | `~/Library/LaunchAgents/`, `gui/<uid>` domain |
| Windows | SCM service `pumasi-agent`, LocalSystem, automatic start | - |

All restart the agent when it exits (`Restart=always`, `KeepAlive`, SCM
failure actions with `failure_actions_on_non_crash_failures`). On Windows
the service runs `pumasi ... service run -- <options>`, which hands the
main thread to the service dispatcher (`windows-service`) and runs the
agent on its own runtime, logging to `<home>/logs/agent.log`.
`--ticket` stores the ticket as `<home>/agent/join.ticket` (mode 0600);
`agent start` joins with it while there is no membership yet, and deletes
it afterwards.

### Signed rollouts

1. `pumasi upgrade rollout FILE...` reads target, version and protocol of
   each file, refuses a protocol other than its own without `--force`, and
   uploads each binary with `AdminOp::UploadRelease` in 8 MiB chunks. The
   control plane appends them to `<cluster dir>/releases/<sha256>.part`
   and renames the file once its SHA-256 matches (a binary already there
   is not sent again).
2. `AdminOp::Rollout` makes the control plane sign, per binary,
   `"pumasi/release/v1\0" || postcard(Release { cluster key, ReleaseFile
   { target, version, protocol, sha256, size }, created })` with its
   endpoint key, the key agents dialed when they joined. The record is
   stored under `meta.rollout`; binaries of earlier rollouts are deleted.
3. Each agent tells the control plane in its hello whether it can upgrade
   itself: the SHA-256 of its binary and its opt-in (`UpgradeHello`).
   Owner machines accept by default, providers only with
   `--auto-upgrade`. A node is due when the rollout has a binary for its
   platform with another hash, it accepts, and it has not failed with
   that binary. Every scheduling pass sends `ToAgent::Upgrade` to due nodes
   with no running task; of the due nodes that are busy, one at a time is
   drained (gets no new tasks). A node sent a release gets no tasks until
   it reconnects, reports a failure, or 15 minutes pass.
4. The agent checks the release (signature against its cluster's key,
   target, opt-in, not failed before) before downloading anything, then
   fetches the binary in chunks over its own connection and checks size and
   SHA-256. It copies it next to its binary (same filesystem), runs
   `<new> --version` (must exit 0 and print the release version), backs the
   running binary up to `<data dir>/upgrade/previous`, writes
   `upgrade/pending.json` and renames the new file over the binary
   (Windows: the running file is renamed to `<exe>.old` first, since a
   running executable can be renamed but not overwritten). `serve` returns
   `AgentExit::Upgraded`; the CLI `exec`s the binary again with the same
   arguments on Unix (same PID, so systemd and launchd keep tracking it),
   spawns it on Windows, or under the Windows service exits with code 75,
   which the failure actions turn into a restart.
5. The restarted agent sees `pending.json` with its own hash: it is on
   trial. The first `Welcome` commits the upgrade (deletes the file). A
   `Rejected` reply, 5 minutes without reaching the cluster, or a fourth
   start without a welcome (a crash loop under a service manager) puts
   `previous` back, records the release in `upgrade/failed.json` and
   restarts again. Refusals and failures go to the control plane as
   `FromAgent::UpgradeFailed` and show in `pumasi upgrade status`.

The cluster key is the trust root, so the admin secret (which can start a
rollout) is as powerful as root on every machine that accepts upgrades;
providers keep the choice with `--auto-upgrade`. The control plane follows
after the agents since 1.13 (phase 29); a binary of a newer protocol still
needs it upgraded by hand first.

## Phase 5: Windows

Windows was already a release target, a service host and a WASM executor.
Phase 5 makes Docker and microVM jobs work there too.

### Docker Desktop

Docker Desktop runs Linux containers in a WSL 2 VM and exposes the usual
API on `//./pipe/docker_engine`, which the Docker CLI uses as is. What
changed in the executor is everything that touched host paths: inputs and
outputs travel as tar streams (above), so nothing depends on how Windows
paths, ownership, symlinks or long paths map into the VM. `detect` refuses
a daemon in Windows-containers mode and, for a service whose `PATH` does
not have Docker yet, also looks in `C:\Program Files\Docker\Docker\resources\bin`.
The attached `docker start` CLI is put in a Job Object (below). Docker
Desktop runs only in a signed-in session, so a headless machine offers
WASM and microVM only.

### QEMU with WHPX

The research doc's choice: QEMU with the Windows Hypervisor Platform reuses
the phase 3 QEMU code; Hyper-V's HCS would be faster to boot but is a much
larger integration, deferred. The QEMU command differs from Linux in four
places:

| | Windows | Why |
| --- | --- | --- |
| Accelerator | `-accel whpx,kernel-irqchip=off -accel tcg` | QEMU's own PIC/IOAPIC/LAPIC; WHPX's in-kernel APIC trips up Linux guests on some builds. TCG is the fallback when WHPX cannot start. |
| CPU model | `-cpu Nehalem` under WHPX, `max` otherwise | WHPX takes CPUID leaf 1 from QEMU's model, and `max` there is TCG's list; Nehalem is x86-64-v2, which every WHPX host has |
| TSC | `tsc_early_khz=<host rate>` | no kvm-clock under WHPX; the agent measures the host TSC against the system clock (50 ms) and the guest reads the same TSC |
| Console | `-serial file:<dir>/serial.log` | QEMU's stdio console polls a console input handle that services and NUL stdin lack |

`PUMASI_QEMU_ACCEL` (e.g. `tcg`, `whpx`) and `PUMASI_QEMU_CPU` override the
first two for trying a new machine. Whether WHPX is usable is checked by
loading `WinHvPlatform.dll` from System32 at run time (it exists only with
the feature on) and asking `WHvGetCapability(HypervisorPresent)`; `pumasi
vm status` prints the reason when it is not.

WHPX being present does not mean it works. Nested under Hyper-V (cloud
Windows VMs, GitHub's hosted runners) QEMU's virtio-mmio disks break under
it: the device sees garbage ring indices ("Guest says index 12855 is
available") and the guest never gets its disks. So when the microVM executor
starts on Windows with WHPX it boots one probe VM (guest `probe` mode: copy
a 4 MiB file from the input disk to the output disk) and compares the copy.
If that fails it logs why and runs every microVM in TCG instead, which is
slow but correct. `PUMASI_QEMU_ACCEL` skips the probe. Two more WHPX
quirks are handled in the command: a guest reset is a triple fault that
leaves WHPX stuck ("Unexpected VP exit code 4"), so guests reboot through
ACPI (`reboot=a`), and the host also watches the serial log and stops a
QEMU still running 3 s after the guest said it was restarting.

`pumasi vm setup` on Windows x86_64 downloads a pinned QEMU installer
(Stefan Weil's build, the one qemu.org links to; it has `microvm` and
`whpx`), checks size and SHA-256 while streaming it to disk, and runs it
silently (`/S /D=<vm dir>\qemu`). The installer registers itself for all
users, so this needs an administrator shell; a plain shell gets
`ERROR_ELEVATION_REQUIRED` and a message saying so. A marker file names the
installer, so a newer pin replaces the install. Windows on ARM gets no
QEMU (there is no upstream build); a QEMU on `PATH` would run guests in TCG.

### Job Objects, sparse files, long paths

- Each VMM and each attached Docker CLI goes into its own Job Object with
  `KILL_ON_JOB_CLOSE`. The handle lives as long as the run; if the agent
  dies, Windows closes it and the process dies with it. (Only the
  executor's children are in jobs, not the agent, so the upgrade path that
  spawns the new binary is unaffected.)
- NTFS files are not sparse unless asked: every disk is created with
  `FSCTL_SET_SPARSE` before it is extended.
- Rust's standard library handles paths over 260 characters; QEMU does not,
  so the agent warns when the VM directory path is long enough for task
  disks to cross that limit.

### Firewall

`pumasi service install` adds an inbound UDP rule for the binary on private
and domain networks (`netsh advfirewall`), since a service never gets the
firewall prompt and its direct QUIC paths would be dropped (the relay still
works). Public networks are left closed. `service uninstall` removes it.

### CI

The `microvm (windows, qemu)` job builds the guest init on Linux, embeds
it (`PUMASI_EMBED_GUEST`), runs `pumasi vm setup` (kernel and the pinned
QEMU installer, cached between runs), boots an image with `pumasi vm run`,
and runs the microVM end-to-end test. Hosted runners have nested WHPX with
the broken disks described above, so the probe VM fails there and the runs
go through the TCG fallback; WHPX itself is verified on a real PC. The release workflow builds
the guest for x86_64 and aarch64 and embeds the matching one in all six
binaries.

## Phase 6: Macs and availability

### Old Intel Macs

The x86_64 macOS binary is built with `MACOSX_DEPLOYMENT_TARGET=10.15`
(Rust supports 10.12), the last macOS of the oldest 2013-2014 Macs. CI
builds it on the `macos-15-intel` runner, checks the Mach-O minimum OS
with `vtool` and that Virtualization.framework is not among the linked
libraries, and runs the tests and the service/upgrade script there.
Catalina Macs run WASM jobs; Docker Desktop and current QEMU builds do not
support these macOS versions, so Docker stays off on old Macs.

### Virtualization.framework

The `vz` backend replaces the untested macOS QEMU path as the default from
macOS 11 (QEMU stays selectable). Two constraints shape it:

- The framework serves only processes signed with the
  `com.apple.security.virtualization` entitlement; an ad-hoc signature is
  enough. `pumasi vm setup` (and the agent when it starts) writes a copy of
  the running binary to `<vm dir>/pumasi-vz` and signs it with
  `/usr/bin/codesign`; `pumasi-vz.source` holds the BLAKE3 of the binary
  it came from, so an upgraded agent re-signs a fresh copy. Each VM runs as
  `pumasi-vz __vz-run <dir>/vz.json`, which `main` intercepts before
  parsing arguments: a VMM process like Firecracker or QEMU, killed at the
  deadline. The agent's own binary is never re-signed, because upgrades
  compare its SHA-256.
- macOS 10.15 lacks the framework, and a linked framework that is missing
  stops a binary from starting. So `microvm/vz.rs` loads it with `dlopen`
  and talks to it through the Objective-C runtime (`objc2` for messages,
  `block2` for the start completion handler); classes are looked up by
  name.

The helper builds a `VZVirtualMachineConfiguration`: `VZLinuxBootLoader`
with the kernel, the initramfs and the command line (`console=hvc0`), one
`VZVirtioBlockDeviceConfiguration` over a `VZDiskImageStorageDeviceAttachment`
per disk (raw images; the agent already pads them to 4 KiB), a virtio
console on its stdout (the task's `console.log`) and an entropy device,
with CPUs and memory clamped to what the framework allows. It validates
the configuration, starts the VM on the main queue and runs the main run
loop until the VM stops; a guest reboot stops a VZ VM. The agent also
watches `console.log` for the kernel's "reboot:" line, as it does for
WHPX, in case a VM lingers.

VZ devices are virtio-pci; the Firecracker 1.10 kernels used elsewhere have
virtio-mmio only. Firecracker's 1.15 CI configuration for 6.1 has PCI and
virtio-console, so Apple Silicon boots its arm64 `Image` (6.1.155) as is.
On Intel, `VZLinuxBootLoader` boots a bzImage, which Firecracker does not
publish: `scripts/kernel/build.sh` builds one from the same configuration
plus `CONFIG_EFI` and `CONFIG_EFI_STUB` (pinned source and config hashes,
fixed build timestamp, user and host), and
`.github/workflows/guest-kernel.yml` runs it on every change to the script.
The framework enters an Intel kernel through its EFI stub: the first
build (`guest-kernel-6.1.155-1`, pinned up to 1.3.0) had no stub and never
ran an instruction there (empty console, idle vCPU, found on a 2014 iMac
on Big Sur). On main, the first build whose SHA-256 equals the pin in
`setup.rs` is published as the prerelease named in the workflow's
`KERNEL_TAG`, now `guest-kernel-6.1.155-2` (not "latest", so the install
scripts keep finding the pumasi release); later builds are compared with
it. The kernel file is `vz-kernel` on macOS so a phase 3 `vmlinux` there is
not used by mistake. A `vz-kernel` whose SHA-256 is not the pin is an
older pin, so `pumasi vm setup` and the agent at start replace it
(`setup::refresh_vz_kernel`); kernels on Linux and Windows are never
replaced, since people use their own. Kernels after 6.1 have an ACPI and
EFI stub regression under Virtualization.framework on x86_64 (upstream
bugzilla 217485), one more reason to stay on 6.1.

Hosted Mac runners are VMs without nested virtualization, so CI checks the
helper up to the framework's answer (signing, entitlement, the
`__vz-run` path through the Objective-C calls); guests are booted on real
Macs.

### Availability policy

`availability.rs` holds the owner's policy (`--only-on-ac`,
`--idle-minutes`, `--hours`) and a `Probe` that reads the machine:

| | Power | Idle time |
| --- | --- | --- |
| macOS | `pmset -g batt` | `HIDIdleTime` of `IOHIDSystem` via `ioreg`: system-wide, so a LaunchDaemon sees it |
| Linux | `/sys/class/power_supply`: on battery when a battery discharges and no mains/USB supply is online | most recent of terminal access times (`/dev/tty<N>`, `/dev/pts/*`, as `w` shows) and logind's idle hint for graphical sessions; nobody logged in is idle |
| Windows | `GetSystemPowerStatus` | `GetLastInputInfo`, own session only; a service in session 0 reports that it cannot tell |

No battery counts as AC power; idle time that cannot be read pauses the
node with the reason instead of guessing. The agent evaluates the policy
every 15 s on a blocking thread and keeps the answer in a `watch` channel.
The hello carries the state at connect time, so a node that joins on
battery is never placed a task, and `FromAgent::Availability` reports each
change. The control plane keeps it as `NodeRuntime::paused`: paused nodes
get no new tasks, running tasks finish (a laptop that then sleeps is
handled like any node that goes silent), and `NodeView::paused` shows the
reason in `pumasi status`.

Two related defaults: `--max-cpu-percent` makes the node report that share
of its CPUs as `NodeInfo::cpus`, which the scheduler now compares with an
image job's vCPUs (and Docker containers of jobs without a CPU limit get
`--cpus` at the cap); and default slots are one per offered CPU but at most
one per GiB of memory beyond the first two, so a 4 GiB laptop runs two
tasks at once.

## Phase 8: the cluster file store

### Store and tags

The control plane runs an iroh-blobs file store in `<cluster dir>/blobs`.
Everything in it is content-addressed by BLAKE3 and verified in 16 KiB
chunk groups on the way in, so a transfer can stop anywhere and resume
from what the receiver already has. A set of files is a *collection* (a
hash sequence of the names blob and the files), and a dataset version,
a task's output, a job input and a private image are each one collection.

Tags are the references garbage collection keeps; everything without a
tag is deleted by the store's GC (every `gc_interval`, 10 minutes):

| Tag | Keeps |
| --- | --- |
| `ds/<name>/<version>` | a dataset version |
| `out/<job>/<index>`, `chk/<job>/<index>/<attempt>` | a task's (or check run's) stored output until the job's output dataset is made |
| `in/<job>/<root>` | a collection an unfinished job mounts |
| `up/<root>` | a committed upload no job has used yet (24 hours) |
| `img/<job>/<arch>/<digest>` | a private image an unfinished job runs |
| `job/<id>` | a job's combined outputs while they become a dataset |

The control plane's state (redb) is the source of truth; a worker task
applies tag changes the state machine sends it, and on start it reconciles
the store's tags with what the state says should exist. Data pushed but not
yet named by a report or commit is kept for two hours by a protect
callback, so the GC cannot delete an upload between its push and its
commit. Removing a dataset deletes its tag; the space comes back at the
next GC once no other tag shares the blobs.

### Datasets, uploads and downloads

`pumasi store put` imports the files into a temporary local store (by
reference, so nothing is copied), asks the control plane what it lacks of
the collection (`StoreUpload`, which also lets the CLI's endpoint push that
one collection for an hour), pushes only the missing chunk ranges and then
commits (`StoreCommit`): a new version of the dataset, unless the root is
the same as the latest version's. The quota check (account quota or the
default) happens at commit. An iroh-blobs push returns once the data is
written to the stream, so the pusher then observes the receiver's bitfield
of the last blob it sent until it is complete before closing the
connection.

`pumasi store get` (`StoreOpen`) lets the CLI's endpoint read the named
collections for an hour, fetches them into `<dest>/.pumasi-partial` (an
iroh-blobs store, so a second run continues where the first stopped) and
then moves the files out. Bytes the control plane serves to the CLI are
charged as egress to the dataset's (or job's) account.

### Jobs

`files = ["store:NAME[@VERSION][/PATH]"]` becomes a `MountRequest`; at
submission the control plane resolves it to a `Mount` (collection root,
selected path, place under `/input`) and fixes the version, so a job reads
the same data on every retry. `{shard}` in a reference makes per-task
mounts. Local `files` over 16 MiB are uploaded first and mounted from the
upload. `output = "store:NAME"` sets the job's output dataset.

Tasks with mounts, an output dataset or a private image go only to agents
of protocol 8 or later. The assignment carries the mounts, the output mode
(`Inline` for old agents, `Auto`: in the report up to 32 MiB, else stored,
or `Store`), the private image and up to four peers that have the
collections cached. The agent fetches each mount into its cache from the
peers first and from the control plane otherwise (four attempts, keeping
partial data), places the selected files in a staging directory that
becomes `/input` (preopened for WASM, streamed as a tar into Docker,
written to the input disk of a microVM), and pushes a stored output as a
collection before it reports `FromAgent::Report { report, stored }`. The
control plane checks that the collection is complete in its store and that
its size matches before it accepts the result; `output_digest` (result
digest v2) includes the stored root, so a check run that stored different
bytes disagrees. Leases of store tasks get 10 minutes plus one second per
4 MiB mounted on top of the task timeout.

When a job ends, the stored outputs of its tasks are combined into one
collection (`task-<index>/...`) and become a version of the output dataset,
or of `job-<id>`; the per-task tags are then dropped.

### Node caches

Each agent of protocol 8 keeps its own iroh-blobs store in
`<agent dir>/store` with a `cache/<root>` tag per cached collection and a
size cap (`--store-cache`, 20 GiB). Least recently used collections not in
use by a running task are untagged when it is over the cap, and the
store's GC reclaims them. The agent tells the control plane what it has
(`FromAgent::StoreState`, a full list at connect and changes after), which
the scheduler uses for the peer list. Agents serve their cache read-only
on the blobs ALPN; a collection's hash works as the read capability, and
nodes learn only the hashes of what they are given.

### Private images

`pumasi secret set registry/<host> user:password` stores a login in the
`secrets` table (it is never sent to nodes and `secret ls` shows only
names). A Docker or microVM job whose image's registry has a login is
*private*: before its tasks can run, the control plane resolves the image
for each architecture among the nodes that could run it, downloads the
manifest, config and layers with the login, and imports them as one
collection (`image.json`, `config.json`, `layers/<digest>`). Nodes fetch it
like a mount, from peers or the control plane. Docker nodes turn it into a
`docker save` archive streamed into `docker load` as
`pumasi-image:<digest>`; microVM nodes build their read-only root disk from
the layer files the same way as from a registry pull. A node that already
has the digest loaded skips the download. If the image cannot be pulled
on any architecture, the job's pending tasks fail with the reason, shown in
`pumasi job` as *preparing*.

### Billing and quotas

Every `storage_bill_every` (an hour) the control plane charges each
account `bytes x seconds x rate / (GiB x 30 days)` for its dataset
versions, uploads and the stored outputs of unfinished jobs, as `Storage`
ledger entries paid to the owner. The rate depends on the control plane's
disk class (`cluster start --storage-class`): `StoragePolicy` holds the
HDD and NVMe rates, and `CuRates::storage_gib_month` is the SSD (and
unknown) rate. Sub-milli-CU amounts carry over like task charges.
Downloads are `Egress` entries at `CuRates::egress_gib`. Accounts have an
optional quota in bytes, with a default in the storage policy.

## Phase 9: GPUs and microVM devices

### Device profiles

Besides the performance profile, an agent of protocol 9 sends a
`DeviceProfile` signed with its node key (`pumasi/devices/node/v1`): every
GPU with its vendor, PCI address, memory, driver, compute capability,
benchmark (FP32 GFLOPS, memory bandwidth, challenge hash rate), whether it
drives a display, and which executors may use it (`docker`, `vfio`), plus
whether its microVMs can have a network card. The control plane verifies
the signature, keeps the latest profile per member (`member_devices`) and
shows it in the status and `pumasi node`. Detection (`crates/agent/src/gpu`)
never fails an agent: what it cannot find goes into the profile's notes.

- NVIDIA: NVML is loaded at run time (`libnvidia-ml.so.1`, `nvml.dll`), so
  machines without the driver simply have no NVIDIA GPUs. The benchmark
  uses the CUDA driver API (also loaded at run time) with PTX generated by
  the agent: an FMA loop for FP32, a device-to-device copy for bandwidth,
  and the challenge kernel for the hash rate. The PTX hash kernel is
  generated from a small instruction list that a unit test runs on the CPU
  against `gpu_hash`, so the GPU and CPU agree on every answer.
- AMD (Linux): sysfs gives the PCI devices, memory size and render node;
  the KFD topology gives SIMD count and clock, from which FP32 is
  estimated (16 lanes per SIMD on GCN/CDNA, 32 on RDNA, an FMA per lane).
- macOS lists GPUs from `system_profiler` for information only.
- A GPU is `docker` when Docker can reach it (NVIDIA Container Toolkit:
  an `nvidia` runtime, a CDI spec or `nvidia-container-cli`; Docker
  Desktop on Windows; AMD needs `/dev/kfd` and the render node), and
  `vfio` when it is bound to `vfio-pci`, every other member of its IOMMU
  group is bound to `vfio-pci`, driverless or a bridge, `/dev/vfio/<group>`
  opens, it drives no display, and the GPU guest bundle and QEMU with KVM
  are installed.

### Requests and scheduling

`JobSubmission::gpu` is a `GpuRequest`: a count per task (0 for all of the
node's GPUs), an optional vendor and a minimum memory. job.toml's `gpus`
and `gpu = {vendor, min_vram_gb}` fill it; the old `docker.gpus` string is
refused in new submissions, and stored jobs that had it become "all NVIDIA
GPUs" when loaded. GPU requests are for image jobs only.

The scheduler treats GPUs like slots: a node is eligible only when it
speaks protocol 9, is not being timed (below), and `GpuRequest::pick`
finds enough free GPUs that match and that the job's executor may use.
It picks the smallest GPUs that fit, so big ones stay free for jobs that
need them, records them as busy for that task (`NodeRuntime::gpu.busy`),
and names them in `TaskAssignment::gpus` (trailing field). A node without
GPUs, or with too few free ones, never gets the task. The agent maps the
indices back to its profile: Docker gets `--gpus "device=<uuid>,..."`
(NVIDIA) or `--device /dev/kfd --device <render node>` with the groups that
own those nodes (AMD), and `PUMASI_GPUS` lists the indices; microVMs get
the GPU and its IOMMU group passed through.

### Billing

`Metered` carries the summed GFLOPS and memory of the run's GPUs, and
`CuRates` two new rates: `gpu_tflops_hour` (0.1 CU per TFLOPS-hour) and
`gpu_vram_gib_hour` (0.3 CU per GiB-hour), charged on the billed wall time
like memory. The receipt gets a trailing `GpuBilling` (GPU names, GFLOPS,
memory and the GPU part of the exact price) and is countersigned under a
new domain (`pumasi/receipt/cluster/v3`) when it has one; receipts without
GPUs keep the v2 message, so old receipts verify unchanged and
`Receipt::decode` reads both layouts.

The GFLOPS billed for a GPU are the profile's for owner machines. For
providers, a GPU is timed by the control plane before it gets work: a
`GpuChallenge` asks for 64 values of `x` with `gpu_hash(seed, x) < target`,
where the target is sized for half a second at the claimed hash rate. The
control plane checks every answer and divides the expected work by the
round-trip-corrected time. A wrong answer is a strike and bills 0; a GPU
slower than claimed (with 25% slack) is billed in proportion, and one
claiming more than twice what was timed is timed again and struck the
second time. A GPU that cannot run the challenge (no CUDA, hash rate 0) is
billed at `REFERENCE_GPU_GFLOPS` (10 TFLOPS) at most. After GPU runs on a
provider, its GPUs are timed again at the result-check rate (at most every
10 minutes per GPU). This keeps the billed throughput honest; it does not
check results, which for GPU work are not deterministic (see "Not yet").

### MicroVM network

A microVM task with `network = true` boots on QEMU with a virtio-net card
attached to `-netdev socket,connect=127.0.0.1:<port>`, or on vz with a
virtio-net card over `VZFileHandleNetworkDeviceAttachment` (below). The
agent listens on that port (`microvm::net::Gateway`, one per task, closed with the VM)
and runs a user-space TCP/IP stack (smoltcp) as the guest's gateway
`10.0.2.2`; the guest is `10.0.2.15/24` (the guest init configures `eth0`,
the default route and `resolv.conf` from `RunSpec::network`). smoltcp runs
in any-IP mode: when the guest sends a SYN to an allowed destination, the
gateway adds a listening socket for exactly that address and port before
the frame is processed, then connects from the host to the same address
and copies bytes both ways with bounded buffers (256 KiB per direction).
Refused destinations have no socket, so smoltcp answers with a reset.
Allowed means public unicast IPv4: not RFC 1918, CGNAT, loopback,
link-local, multicast, broadcast, documentation, benchmarking or reserved
ranges, not an address this host can bind (its own), and not port 25. DNS
queries to the gateway are answered from the host's resolver (A records,
filtered the same way). Since 1.18 UDP to allowed addresses, IPv6, per-job
allow lists and caps go through the same gateway ("Phase 34"); ICMP is
dropped. Firecracker cards need TAP devices and root, so Firecracker nodes
run network tasks on QEMU when it is installed, on TAP devices when the
agent runs as root (1.18), and report `microvm_network` accordingly; the
scheduler sends network tasks only to nodes that report it.

On macOS 11+ (the vz backend, which includes the 2013-2014 Intel Macs that
run Big Sur) the helper gets the gateway's address in `vz.json` (`net`).
It makes an `AF_UNIX` `SOCK_DGRAM` socket pair (1 MiB send and 4 MiB
receive buffers, as Apple advises), hands one end to
`VZFileHandleNetworkDeviceAttachment` on a `VZVirtioNetworkDeviceConfiguration`
(MAC `52:54:00:12:34:56`, the same as QEMU's), and joins the other end to
the gateway with two threads (`net::bridge_datagrams`): one datagram is one
Ethernet frame, re-framed with QEMU's 4-byte length. So vz and QEMU guests
meet the same gateway, the same policy and the same tests (the gateway
test runs over both framings). A frame the VM's socket has no room for
(macOS answers `ENOBUFS` instead of blocking) is retried for a few
milliseconds, then dropped as a busy link would; TCP sends it again. The
framework's own `VZNATNetworkDeviceAttachment` is not used: it would put
the guest behind the host's NAT, where it could reach the LAN and the
host, around the policy. The guest kernels (Firecracker's 1.15 CI
configuration, and the Intel bzImage built from it) have `virtio_net`
built in, so nothing changes in the guest.

### GPU passthrough (experimental)

With GPUs in the assignment, the microVM executor boots QEMU's `q35`
machine (a PCI bus; disks and the network card become virtio-pci) with a
`vfio-pci` device for every function in the GPU's set, the GPU guest
kernel (`<vm dir>/gpu/vmlinux`: Firecracker's 6.1 configuration with
loadable modules) and a read-only driver disk labeled `pumasi-gpu`
(`drivers.ext4`). The guest init mounts it, loads the modules in
`modules.order` with `finit_module`, creates `/dev/nvidiactl`,
`/dev/nvidia<N>` and `/dev/nvidia-uvm*`, bind-mounts the driver's
libraries and tools at `/usr/local/nvidia/{lib64,bin}` (where CUDA images
look) and adds them to `LD_LIBRARY_PATH` and `PATH`.
`scripts/kernel/build-gpu.sh` builds the bundle from pinned kernel sources
and an NVIDIA driver release (its open kernel modules, so Turing and
newer). It has not run in CI: GPU hosts are checked by hand.

## Phase 10: cluster management

Everything in this phase lives in the control plane (`manage.rs`,
`access.rs`); agents and the agent protocol are unchanged.

### Labels, taints and selectors

A node's labels are its built-in labels, computed from what it reports
(`name`, `os`, `arch`, `role`, `account`, `executor` and `gpu` with one
value per executor or GPU vendor, `gpus`, `disk`), plus the user labels in
its `NodeConfig`. Label sets are multi-valued, so `executor=docker` matches
a node that offers WASM and Docker. User labels cannot reuse a built-in
key. A `Selector` is a list of terms, all of which must hold: `key=a|b`
(In), `key!=a` (NotIn, also true when the key is missing), `key`
(Exists) and `!key` (NotExists); job.toml writes it as a table of
strings, `"!value"`, arrays or booleans. A `Taint` is `key` or
`key=value`; a node with taints is eligible only for jobs whose
`tolerations` cover every one (`key` tolerates any value, `*` everything).
`NodeConfig` also holds `cordoned`. Configs are keyed by endpoint id and
deleted with the member.

### Priorities and preemption

The queue is ordered by job priority (higher first), first in, first out
within a priority; retries and check runs go to the front of their
priority band. `schedule()` walks it in order. For each run it first looks
for an eligible node as before (now also: not cordoned, taints tolerated,
selector matches, account within quota). If there is none, `preempt_for`
looks for a node that would be eligible with some runs of strictly lower
priority stopped, and picks the one that needs the fewest victims and the
lowest priorities, taking the newest run first among equals. The victims
are cancelled on the agent and requeued at the front of their band; the
run takes their place in the same pass. Preempted and drained runs are
counted in `preempted` per run and subtracted from `attempts` when
comparing with `max_attempts`, so being moved never fails a job. `drain`
cordons the node and evicts every run on it the same way.

### Quotas

`AccountQuota` caps an account's running tasks (`slots`), GPUs in use,
CU spent in any 24 hours, the highest priority its jobs may ask for, and
store bytes (the phase 8 storage quota, folded into the same view). Slot
and GPU usage is counted from the nodes' running runs; a run over either
cap stays queued (`within_quota`), and later runs of other accounts are
still placed. Spending is noted on every `Charge` and `Transfer` the
ledger writes (`note_spend`, rebuilt from the last day of ledger entries at
start); an account at its daily cap can still use its own machines, which
cost nothing. `max_priority` is checked at submit: admin tickets are
unlimited without one, submitter tickets get 0.

### Access tickets

`pumasi access create` makes an `AccessRecord` (secret, name, role, expiry)
and returns a ticket in the admin ticket format (`pumasiadmin...`) with
that secret, so `pumasi login` takes either. The admin handler maps the
secret to a `Caller`: the cluster admin secret is `Admin`, a live access
record is its role, anything else is refused. `access::admit` checks each
call against the role before it runs: viewers get read-only calls;
submitters get their own account's jobs, receipts, ledger, datasets and
schedules, with `account` fields pinned to theirs and anything of another
account refused (including mounting another account's dataset);
everything else needs an admin. `access::scope` then filters replies
(status jobs, accounts, datasets, store usage, quotas, schedules) to the
submitter's account. Revoking deletes the record; the next call with it
fails. Access ids are a short BLAKE3 digest of the secret, never the
secret itself, but the records hold the secret, so `state.redb` is as
sensitive as `admin.ticket`.

### Schedules and dependencies

A `ScheduleSpec` keeps a whole `JobSubmission` (with its inline files, up
to 16 MiB) and a cron expression: five fields with lists, ranges and
steps, or `@hourly`, `@daily`, `@weekly`, `@monthly`, evaluated in the
control plane's local time (day of month and weekday are OR'ed when both
are restricted, as in cron). `tick()` submits due schedules; a run whose
previous job has not finished is skipped (and recorded as the last error)
unless `overlap` is set. The next time is computed from now, so a control
plane that was down submits one catch-up run, not one per missed slot.

`after` names jobs that must exist at submit. A job with unfinished
dependencies is kept out of the queue in `waiting`; when a dependency
ends, `release_waiting` queues the job once all have succeeded, or fails
its tasks with a `not run: ...` error naming the dependency (a
cancelled dependency counts as failed). Waiting is recomputed from the jobs at start.

### Apply

`pumasi apply -f cluster.toml` resolves the file on the CLI (job files are
read relative to it, like `pumasi run`) into an `ApplySpec` and sends it
in one call. The control plane compares each listed node's config, each
listed account's quota and each schedule with what it has, writes only
the differences and returns one line per change; `--dry-run` returns the
lines without writing. Nodes and accounts the file does not mention are
untouched, schedules too unless `--prune`. A node the cluster does not
know is reported as skipped. Applying the same file twice returns no
changes the second time.

## Phase 11: monitoring

### Node metrics

Agents of protocol 10 (`MONITOR_PROTOCOL`) sample their machine every
`METRICS_EVERY_SECS` (5 s, `agent/src/metrics.rs`) and send
`FromAgent::Metrics(NodeMetrics)`: CPU use and the one-minute load,
memory used (total minus available), the disk holding the data directory
(the longest mount point that is a prefix of it), network byte counters
summed over non-loopback interfaces, the hottest plausible temperature
sensor, the running task count, and for each GPU of the device profile its
use, VRAM, temperature and power (NVML through the same `libloading`
handle as detection for NVIDIA, the amdgpu sysfs files for AMD on Linux;
GPUs bound to `vfio-pci` are skipped). sysinfo needs two refreshes to
measure CPU, so the sampler lives as long as the agent.

The control plane (`cluster/src/monitor.rs`) keeps per node the latest
sample, the network rates derived from consecutive counters, and three
tiers of averaged points: 10 s steps for the last hour,
1 min steps for 24 hours and 10 min steps for the retention period
(`--metrics-retention`, 7 days by default), each capped by the retention.
A point averages its samples, except temperature, which keeps the
maximum. Finished points of every tier are written to the `metrics`
table keyed by (node, tier, step start) every 15 s and pruned hourly; at
shutdown the unfinished steps are written too, and a finished step
replaces its part-done row (1.6: before, the 10 s tier was memory only).
`AdminOp::Metrics { node, since_secs }` returns `MetricsView`: every node's
latest sample, and with a node the finest tier that covers `since_secs`
(`step_secs` says which), plus `ClusterMetrics` (queued runs per priority,
running runs, waiting jobs, runs held by quotas, run outcomes, preemptions
and check mismatches since start, firing alerts).

### Events

`Monitor::event` appends an `EventView` (sequence number, time, level,
kind, node, job, account, message) to a ring of the last 10,000 and to the
`events` table, flushed with the metrics and pruned by the same
retention. Kinds: `node.joined`, `node.online`, `node.offline` (with the
runs it lost), `node.paused`, `node.resumed`, `node.suspended`,
`node.removed`, `job.submitted`, `job.succeeded`, `job.failed`,
`job.cancelled`, `task.failed` (a run that will not be retried, or a
failed attempt), `task.preempted`, `check.mismatch`, `upgrade.failed`,
`alert.firing` and `alert.resolved`. Job ends are found by checking the
jobs that were active once a second. `AdminOp::Events { after,
since_unix, limit }` is cursor-based: `pumasi events -f` passes the last
sequence number it printed.

### Live output

For WASM and Docker runs (not checks), the agent gives the executor a
`LiveOutput` buffer: Docker's stdout and stderr readers copy into it as
they read (`read_capped_live`), WASM attaches its memory pipes. A
streamer task sends what is new every 200 ms as `FromAgent::Logs { task,
stdout, stderr }`, up to the same cap as the final output. The control
plane accepts it only from the node running that attempt (generation
checked) and keeps it until the run's report arrives; then the stored
output takes over. `AdminOp::Logs { job, index, attempt, stdout_from,
stderr_from }` returns a `LogChunk` with the bytes from those offsets (at
most 1 MiB each), the task state, `done` and `live` (false when the output
comes only at the end, as for microVM runs on agents older than 1.6; see
[live microVM output](#live-microvm-output)). `pumasi logs -f` polls every 200 ms, so output reaches the
terminal within about 0.4 s plus one round trip.

### Alerts and webhooks

`AlertPolicy` holds the rules: node offline (not cordoned) for
`node_offline_secs`, failure rate over a window with a minimum run count,
disk percent (each node's and the control plane's own data directory,
measured every minute), temperature, benchmark drop, SMART warnings from
the node's profile and check mismatches. Each `Option` is a threshold or
off. `evaluate_alerts` runs every tick; stateful rules are kept in
`firing` keyed by (rule, subject) and send a notice when they start and
when they clear; benchmark drops and check mismatches are one-off notices.
A node counts as offline from its last heartbeat, or from the control
plane's start for nodes that were already offline then, so a restart does
not page for machines that were off.

Webhooks (`webhooks` table) have a name, URL and format: Slack (also
Mattermost) and Discord payloads with the message text, or JSON with
every `Notice` field (`cluster`, `status`, `rule`, `subject`, `level`,
`message`, `unix`, `since_unix`). Notices go through a channel to a worker
that posts each one with up to three attempts (2 s and 10 s apart; a 4xx
other than 429 stops), and records sent, failed and the last error per
webhook. URLs are secrets in effect: views show only `scheme://host/…`,
and errors are stripped of the URL. `pumasi webhook add` sends a test
notice (`AdminOp::TestWebhook`) and reports the result. The policy is in
`meta.alert_policy`; `apply` can set both from `[alerts]` and
`[webhooks.NAME]` (`url_env` reads the URL from the environment of the
machine running `apply`).

### Prometheus

`--metrics-addr` starts a small HTTP/1.1 server (`prometheus.rs`) that
answers `GET /metrics` with the text exposition format 0.0.4, `/healthz`
with `ok`, and anything else with 404 or 405; `--metrics-token` requires
a bearer token (compared in constant time). Families: `pumasi_build_info`;
per node (`node`, `node_id` labels) `node_up`, `node_slots`,
`node_running_tasks`, `node_cpu_score`, `node_last_seen_timestamp_seconds`,
`node_rtt_seconds`, `node_cpu_usage_ratio`, `node_load1`, memory and disk
used and total bytes, network receive and transmit byte counters,
`node_temperature_celsius`, `node_metrics_age_seconds`; per GPU (plus a
`gpu` label) utilization, memory, temperature and power; and for the
cluster `queued_runs{priority}`, `running_runs`, `waiting_jobs`,
`quota_blocked_runs`, `jobs{state}`, `jobs_finished_total`,
`runs_total{outcome}`, `preemptions_total`, `check_mismatches_total`,
`events_total{level}`, `alerts_firing{rule}`, `account_balance_cu` and
`account_held_cu`, `store_bytes` and the control plane's disk. Families
with no samples are left out. A strict parser in
`pumasi_proto::monitor::lint_exposition` checks the output in tests, and
CI also runs `promtool check metrics` on it.

### Roles

Viewers may call `Metrics`, `Events`, `Logs` and `Alerts`. Submitters may
read metrics and alerts, read `Logs` of their own account's jobs only, and
see only events with no account or their own. Changing the policy and
webhooks needs an admin.

## Phase 12: the web dashboard

### Where it runs

`pumasi ui` (`crates/dashboard`, started by `cli/src/ui.rs`) is an HTTP
server on the admin's own machine, 127.0.0.1:7400 by default. Browsers
cannot speak iroh QUIC, so the server is the bridge: it keeps one
`AdminClient` connection to the control plane (reopened when it closes,
`backend.rs`) and turns every page, button and API call into admin calls.
The control plane serves nothing new and opens no port; the dashboard
reaches any cluster the CLI can. The Prometheus server of phase 11 stays
in the control plane, because scrapers want a stable address there.

### Sign-in and roles

There are no dashboard accounts. A session holds the secret of a Pumasi
ticket, and `AdminClient::with_secret` makes each call over the shared
connection with that session's secret, so `access::admit` and
`access::scope` apply unchanged: a submitter sees and changes only its
account's jobs and datasets, a viewer only reads, refused calls come back
as the control plane's message. The pages hide what the role cannot do
(from `WhoAmI` at sign-in), but nothing depends on that.

- The URL `pumasi ui` prints has a random 160-bit token; opening it starts
  a session with the ticket `pumasi ui` runs with (`--admin`, or the saved
  one). `--login-only` drops the token, and listening on anything but
  loopback implies it.
- `/login` takes any ticket of the same cluster (the ticket's cluster id
  must match), checked with `WhoAmI`.
- The JSON API also takes `Authorization: Bearer <ticket>` per request.

Sessions live in memory (12 hours idle) behind an `HttpOnly`,
`SameSite=Strict` cookie. Requests other than GET need the session's CSRF
token in `X-Pumasi-CSRF` (htmx sends it from `hx-headers` on `<body>`); the
sign-in form checks `Origin`. On loopback the server refuses Host headers
other than its own address (DNS rebinding). Every response carries a
strict Content-Security-Policy (scripts, styles and connections from the
server only; no inline script or style, htmx's eval off), `X-Frame-Options:
DENY`, `nosniff`, `Referrer-Policy: same-origin` (the token never leaves
in a referrer) and `Cache-Control: no-store`. Downloads are always
`attachment` and `application/octet-stream`, so task output never renders
as a page of the dashboard's origin.

### Pages

Server-rendered HTML (maud, compiled into the binary), Korean or English
from the `pumasi_lang` cookie or `Accept-Language`; strings sit side by
side where they are used (`l.t("Nodes", "노드")`). Each page has an
`#live` region that reloads itself with htmx every few seconds and after
a button worked (`HX-Trigger: refresh`); buttons post with htmx and show
the result or the control plane's error in a flash area. Charts are SVG
drawn on the server from `MetricsView` series (`charts.rs`); times are
UTC in `<time>` elements that `app.js` shows in the browser's zone.

- Submitting: the form's job.toml and files (with their relative paths, so
  a folder upload keeps its layout) are written to a temporary directory
  and go through `JobFile::load_split` and `AdminClient::submit`, the same
  path as `pumasi run`, including large inputs through the file store.
  Dataset uploads go through `store_put` the same way.
- Live output: `/jobs/{id}/tasks/{i}/stream` is a server-sent event stream.
  The server polls `AdminOp::Logs` every 250 ms like `pumasi logs -f` and
  sends what is new as JSON (attempt changes reset the view; a UTF-8
  character cut between two chunks waits for the rest).
- Downloads: one inline output file straight from `TaskFiles`; all of a
  job's outputs (inline and stored) or a dataset as a zip (`zip.rs`, stored
  entries, no ZIP64) built in a temporary directory and streamed, the
  directory removed when the response ends. Receipts download in the
  `pumasi receipts --export` format (`ReceiptRow`, now in `pumasi-proto`).

### JSON API

`/api/v1` returns the protocol's own views as JSON, the response enum's
tag dropped. `JobId` now serializes as its hex string in human-readable
formats (and as the same u128 in postcard, so nothing stored or on the
wire changes), because JSON numbers lose precision past 2^53. `POST
/api/v1/op` takes any `AdminOp` in its serde JSON form. The routes are
listed in `assets/openapi.json` (OpenAPI 3.1), and a unit test checks that
the document and the router agree.

### Tests

Unit tests cover the session store, cookies, the language choice, the
zip writer, UTF-8 splitting, chart axes and the OpenAPI listing.
`crates/dashboard/e2e` holds the Playwright tests the `dashboard
(playwright)` CI job runs: a global setup starts a control plane, two
WASM agents and `pumasi ui --url-file` from the debug build, and the tests
sign in with the printed link, refuse a bad token, a bad ticket, a POST
without the CSRF token and a foreign Host header, submit a job of
`fixtures/ticker.wasm` (a WAT module that prints once a second and writes
an output file; a unit test checks it matches `ticker.wat`), follow its
output live, download one file and the zip, drain the node running a
25-second task and see it finish on the other node, create a viewer
ticket and check it cannot drain (in the page or the API), upload and
download a dataset, call the JSON API with a bearer ticket, and switch to
Korean.

## Phase 13: control plane replicas

`crates/cluster/src/ha.rs` replicates the control plane over Raft
([openraft](https://github.com/databendlabs/openraft) 0.9, `storage-v2`).
What is replicated is the state database itself, not commands:

- Every write `Store` makes is a `Batch` of `Op::Put` and `Op::Del`
  (table number, key and value in redb's own encoding; the 30 tables are
  listed in a fixed order by the `tables!` macro in `store.rs`). A single
  control plane applies a batch in one transaction (`Sink::Direct`); with
  replicas, the leader's store sends it to Raft (`Sink::Replicate`), which
  packs pending batches into entries of up to 16 MiB.
- Every replica's state machine applies committed entries to its own
  `state.redb`, writing the applied log id and the membership (table
  `raft_sm`) in the same transaction. So the database holds exactly a
  committed prefix, and a ledger move (`write_ledger`, one batch) is on
  every replica or on none: a failover cannot pay twice.
- The log, vote and purge point are in `raft.redb`. A snapshot is a
  `store::Dump` of every row (`snapshot.bin`), taken after 5000 entries,
  keeping 1000; installing one wipes and reloads the tables. Migrations
  run outside the log, on every replica, when it opens the database.

Only the leader runs the cluster. `server::lead` follows the Raft metrics:
on becoming leader it waits for `ensure_linearizable` (everything
committed is applied), loads `State` from the database and starts the
services of that term (agent and admin handling, the scheduler, timers),
held in `Inner`; on losing leadership, or when `get_read_log_id` (a quorum
round) has failed for `LEASE` (3 s), it stops them, which ends every agent
and admin session. The in-memory state runs ahead of the database by the
batches not committed yet; whatever a dead leader had not committed is
lost exactly as on a single control plane's crash (running tasks are
placed again; their receipts never existed). Reads of the database on the
leader (receipts, the ledger) first wait, up to 5 s, for the writes sent
before them to be applied (`store::InFlight`), so the leader reads what it
wrote.

Followers answer agents with `HelloReply::NotLeader { leader, replicas }`
and admin calls with `AdminResponse::NotLeader { leader }`. `AdminClient`
keeps the candidate list from the ticket, follows the hint, and retries
for up to 30 s a call that was refused or never sent; a call whose answer
was lost is not resent (it may have run). The dashboard uses it, so it
follows the leader too. Agents rotate through their candidates, follow
hints, and back off only after a full round; the leader sends protocol 11
agents `ToAgent::Replicas` whenever the set changes, and they save it with
their membership.

Identity: the cluster key (`secret.key`) is the same on every replica:
receipts and releases are signed with it and agents know the cluster by
its public key. The replica that created the cluster also uses it as its
endpoint key, so agents from before phase 13 keep reaching it; every
other replica has its own `endpoint.key`. Tickets append `replicas` to the
payload (`PayloadV2`); a ticket without it decodes as before.

Joining: `pumasi ha invite` turns replication on the first time
(`enable_ha`: initialize Raft with this replica alone, switch the store's
sink, snapshot and purge so newcomers start from a snapshot) and returns a
`ReplicaTicket` (prefix `pumasireplica`) with a one-use secret. `pumasi
cluster replica` binds its endpoint, sends `RaftReq::Join` over
`pumasi/raft/0` (redirected to the leader if needed), gets the cluster key
back, starts Raft empty, and the leader adds it as a learner, waits for it
to catch up, then makes it a voter. `ha remove` takes a replica out of the
membership. Raft traffic is length-prefixed postcard frames, one stream
per call; only members (and a peer holding a valid invite) are served.

The file store's data is not in the log: every `mirror_every` (30 s by
default) a follower asks the leader for its blob tags (`RaftReq::Tags`)
and fetches what it lacks over the blobs protocol, so after a failover
outputs and datasets are there up to that lag. Uploaded release binaries
are not mirrored.

`pumasi backup` (`AdminOp::Backup { offset }`, chunked with a BLAKE3
digest of the whole file, made in one read transaction and cached for 10
minutes) writes `PUMASI-BACKUP` + postcard of the version, time, cluster
key and `Dump`. `pumasi cluster restore` writes `state.redb` and
`secret.key` into an empty cluster directory; replication starts off.

`crates/cluster/tests/ha.rs` runs three control planes in one process with
a WASM agent: it checks that a replica ticket works once, runs a job,
kills the leader without a clean shutdown in the middle of a 6-task job,
and checks that a new leader finishes it with every task paid once, the
sum of all balances and held amounts unchanged and the owner charged
exactly the job's cost; then the old leader returns as a follower, catches
up, and a third job runs. A second test restores a backup and compares
every row.

## Phase 14: the WebGPU executor (experimental)

A wasm task that asked for a GPU (`gpus = 1`, a `GpuRequest` on a wasm
job) runs WGSL compute shaders on one WebGPU adapter. It is the way to use
GPUs that have no CUDA (Intel and AMD integrated GPUs, old Intel Macs'
GPUs, Apple Silicon) and works on NVIDIA and AMD cards too.

### Host API

`crates/agent/src/webgpu/` adds nine imports in the `pumasi_webgpu`
module to the executor's linker, so every module links whether or not its
task has a GPU (they fail with "this task has no GPU" when it does not):
`adapter`, `shader`, `buffer`, `write`, `read`, `dispatch`, `wait`,
`release` and `error`. They are plain core-module functions over the
module's exported `memory`, because the executor runs WASI preview 1
modules; each is one or two WebGPU calls (`createShaderModule` plus
`createComputePipeline` with `layout: "auto"`, `createBuffer` with
`STORAGE | UNIFORM | COPY_SRC | COPY_DST`, `queue.writeBuffer`, a compute
pass with one bind group, `copyBufferToBuffer` plus `mapAsync`), so a
module written against them moves to the component model's `wasi:webgpu`
(wasi-gfx) without changing its shaders once Wasmtime runs that. Handles
are small integers into a per-task table (4096 objects at most). Since
1.16 there are also imports for textures, samplers, render pipelines,
bind groups and render passes, and for tasks with several adapters (see
[phase 32](#phase-32-gpus-116)).
Failures return -1 and keep the message for `error`; wgpu's validation and
out-of-memory errors are caught with error scopes, everything else with an
uncaptured-error handler and the device-lost callback, and a panic inside
wgpu or a driver drops the device and fails the call.

Limits: the job's `memory_mb` caps the sum of its GPU buffers (separately
from its linear memory), and a buffer must fit the device's
`max_buffer_size`. Waiting on the GPU (`read`, `wait`) polls the device in
50 ms steps and stops at the task's deadline (a timeout) or when it is
cancelled, like the epoch callback does for wasm code. Shaders themselves
cannot be interrupted, so since 1.10 the GPU work runs in a worker
process that the agent kills at that point (see
[phase 26](#phase-26-gpus-110)); before, a shader that never ended was
stopped only by the driver's watchdog. Fuel counts only wasm
instructions. The device is opened at the task's first call with the
adapter's own limits (and, since 1.10, the optional features it has),
and dropped with the task. When the module used the
GPU, a line on its stderr says how many dispatches it ran and how long it
waited for the GPU.

### Adapters and profiles

`WebGpu::detect` enumerates adapters on Vulkan, Metal and DX12 (plus
OpenGL on Linux, for GPUs without Vulkan; `WGPU_BACKEND` overrides it),
drops those that cannot run compute shaders, keeps one entry per physical
GPU on its best backend (Metal or DX12, then Vulkan, then OpenGL only when
nothing else reaches the GPU), and leaves out software rasterizers
(lavapipe, llvmpipe, WARP) unless `--webgpu-software` is given. Each
adapter is matched to the device profile's GPU with the same PCI address
(or the only GPU of its vendor with a matching name) and benchmarked: a
WGSL shader of independent FMA chains, grown until a dispatch takes about
150 ms, gives FP32 GFLOPS of the same kind as the CUDA benchmark's.

The agent sends `FromAgent::WebGpu(SignedWebGpu)` after the welcome
(protocol 12), signed with its node key, every time it connects, with no
adapters when it was started without `--allow-webgpu`. The control plane
checks the signature, that no two adapters claim one GPU, and stores it in
the `member_webgpu` table (replicated like every other write).

### Scheduling and billing

An adapter's slot is the index of its GPU when it is one of the node's
listed GPUs, otherwise `WEBGPU_SLOT_BASE + index` (65536 + index). The
busy set of a node holds slots, so a Docker job and a WebGPU job never get
the same GPU. A wasm task with a GPU request goes to a node whose WebGPU
profile has a free adapter of the right vendor (hardware before software,
then the fastest), and the assignment names the slot; the agent maps it
back to its adapter. Wasm GPU requests take exactly one GPU and no memory
minimum (WebGPU does not report VRAM). Nodes with adapters get the label
`webgpu=<count>`.

The run's receipt carries a `GpuBilling` naming the adapter
(`<name> (WebGPU, <backend>)`) at the GFLOPS it is billed at: trusted
nodes at what they measured; untrusted ones at the CUDA GPU's checked
figure when the adapter is a GPU the cluster timed (a wrong answer bills
nothing), at what the cluster timed over WebGPU since 1.10, else at most
`UNCHECKED_WEBGPU_GFLOPS` (1 TFLOPS). GPU
float results differ between GPUs, so a wasm job with a GPU is not
deterministic (`deterministic` defaults to off for it and cannot be
turned on) and is never re-run to check it.

### Examples and CI

`examples/webgpu` builds `matmul.wasm` (a 16 x 16 tiled matrix
multiplication) and `blur.wasm` (a two-pass Gaussian blur of a PPM image)
for `wasm32-wasip1`, with `src/lib.rs` as a small safe wrapper of the
imports. Both compute the same thing on the CPU inside the sandbox, where
Wasmtime's canonical NaNs make the result bit-identical on every machine,
compare the GPU's answer within a relative tolerance of 1e-3 and print both
times. CI's `webgpu` job runs them on Linux (lavapipe), Windows and macOS
(whatever adapter the hosted runner has; a runner without one is noted and
skipped), and `webgpu-compare` checks that the CPU checksums are identical
across the OSes and the GPU ones within the tolerance, with a table of the
speeds in the job summary. The unit tests run a WAT module through the
imports on the first adapter, and the end-to-end test runs a wasm GPU job
through a real control plane and agent (`PUMASI_TEST_WEBGPU=require` makes
a missing adapter a failure; CI sets it on Linux). Old Intel Macs (Metal
on macOS 10.15, Haswell-era Intel and Kepler GPUs) are checked by hand.

## Phase 15: remote API clients

Programs on other machines use the cluster through `pumasi ui
--api-only` over HTTPS (a tunnel, a proxy or `--tls-cert`) with a
submitter ticket. Phase 15 makes that safe to hand out and useful to
automate.

### Account job policies

`AccountPolicy` (`crates/proto/src/manage.rs`) sits next to an
account's quota: image patterns (`*` and `?`, matched against the name as
given and with Docker's defaults filled in, so `python:3.12` and
`docker.io/library/python:3.12` are the same), `require_digest`,
executors, `deny_network`, a selector appended to every job, the
tolerations a job may carry (`None` = any), the longest task timeout and
the most GPUs per task. `access::admit` calls `State::admit_policy` for
a submitter's `Submit` and `SetSchedule`, so the refusal (`403` in the
API, with the reason) happens before anything is stored, and a schedule
cannot smuggle in what a submission may not. Admin tickets are not bound
by it. Policies are set with `AdminOp::SetAccountPolicy` (`pumasi quota
ACCOUNT --images ...`) or the account's entry in `cluster.toml`, kept in
the table `account_policies`, and shown by `pumasi quota` and `describe
account`.

Each job also records its origin in the table `job_origin`: the name of
the ticket that submitted it (`cluster admin`, an access ticket's name,
or `schedule NAME`), its queue timeout and GPU capabilities, and the image
digests its tasks ran. Agents report a digest per task
(`FromAgent::Image`, protocol 13) after pulling or loading the image
(`docker image inspect`'s repo digest of that repository, else the image
id); at most 16 distinct digests are kept per job.

### Queue timeouts and capacity

`queue_timeout` in job.toml is `JobSubmission::queue_timeout_ms`. The
clock starts when the job could run (its `after` jobs succeeded), and
`tick_queue_timeouts` fails the tasks that are still pending and were
never started once it runs out, with an error that lists every node and
why it did not take the task (`State::why_unplaced`). Tasks that already
started are left alone: the timeout is about waiting for a node, not
about running long.

The reasons come from `State::refusal`, which `fits` now wraps: it
returns a `Refusal` (offline, paused, cordoned, executor missing, cannot
pay, memory, CPUs, image architecture, taint, selector, GPUs, cannot
draw, full...) instead of a bool, so the scheduler, the queue timeout
and `capacity` share one set of rules. `ClusterStatus::capacity`
(`State::capacity`, for the caller's account: a submitter's own, the
owner for others) builds a small synthetic task per executor the account
may use and counts the online nodes that would take it now, plus those
with a free GPU and those whose GPUs can draw, and gives each node its
executors, free slots and GPUs and the reason it would refuse. The quota
is checked once for the account.

### Docker that comes and goes

An agent whose Docker is not usable at startup (Docker Desktop not
started yet) no longer fails: it starts without the executor and a
`DockerWatch` checks `docker version` every 30 seconds. When Docker
appears or disappears it re-marks which GPUs Docker can use, signs a new
device profile, and sends `FromAgent::Executors` (`ExecutorReport`:
executors now, unavailable ones with a short reason such as "Docker
Desktop is not running", and whether its Docker GPUs can draw). The
control plane updates the node, emits `node.executor_unavailable` or
`node.executor_available`, and schedules again. `pumasi status` and
`NodeView::unavailable` show the reason.

### The API over the internet

`UiConfig::api_only` routes only `/api/v1`, `/api/openapi.json` and
`/healthz`, takes bearer tickets only (no cookies, so no CSRF), and drops
the Host check, which guarded browser sessions against DNS rebinding and
would refuse a tunnel's public host name. A bearer ticket is now
resolved with `WhoAmI` (cached for a minute per secret) so handlers know
its name and role; the control plane still checks the secret on every
call. `limit::AuthLimiter` counts failed sign-ins and wrong bearer
tickets per client address (10 in a minute block it for 5 minutes, `429`
with `Retry-After`); the address is the TCP peer, or, for a connection
from loopback or from a `--trusted-proxy` address (1.5.1, for a reverse
proxy on another machine), the header named by `--real-ip-header` (a
client that reaches the port directly cannot choose its own address):
its last address that is not a trusted proxy's. The peer comes
from `ConnectInfo<ClientAddr>`, which the router is served with, plain
or TLS.

`--tls-cert` and `--tls-key` load PEM files into a rustls `ServerConfig`
(ring provider, TLS 1.2 and 1.3, ALPN `http/1.1`). `tls::TlsListener`
implements axum's `Listener`: an accept task hands each connection to its
own handshake task (10 s limit, 256 at once) and queues finished streams,
so a silent client blocks nobody. `pumasi ui --api-only` refuses plain
HTTP on an address other than loopback unless `--insecure-http`.

`GET /api/v1/jobs/{id}?wait=D` asks the control plane for the job, and
while it is not finished sleeps (250 ms doubling to 2 s) and asks again,
until it finishes or `D` (at most 90 s, under Cloudflare's 100 s) runs
out; the answer is the same job view either way. `docs/api.md` is
written as a walkthrough whose `sh` blocks (and hidden `<!-- ci: -->`
lines) `scripts/ci/api-doc.sh` runs in order against a real control
plane, agent and `pumasi ui --api-only`.

### GPU drawing

`gpu.capabilities` in job.toml becomes `JobSubmission::gpu_capabilities`
(`graphics`, `video`; `compute` and `utility` are implied). The agent
passes them as `NVIDIA_DRIVER_CAPABILITIES` (always with `compute,utility`)
to `docker create`, which is what makes the NVIDIA Container Toolkit
mount the EGL, GLX, Vulkan and OptiX libraries on Linux. On WSL 2 (Docker
Desktop) drawing goes through Mesa's d3d12 gallium driver in the image,
which loads the Windows driver's `libd3d12.so` from `/usr/lib/wsl/lib`
and talks to the GPU through `/dev/dxg`. Docker Desktop (seen with 4.80)
gives `--gpus` containers `/dev/dxg` and the CUDA libraries but not
`/usr/lib/wsl/lib`, even with `NVIDIA_DRIVER_CAPABILITIES=all`, although
its VM has the folder. So the agent lends it: with `--docker-wsl-libs`
(`auto`: on Windows hosts, where Docker is Docker Desktop) NVIDIA tasks
that ask for `graphics` get `--volume /usr/lib/wsl:/usr/lib/wsl:ro`.
This is the only host folder a container gets, and the exception is kept
narrow on purpose: read-only, a fixed path in Docker Desktop's VM (not on
the Windows file system), only graphics tasks, and only the GPU driver's
user-mode files, which drive the same `/dev/dxg` every `--gpus` container
already has. `--volume`
rather than `--mount` means a VM without the folder gives an empty one,
so drawing falls back to the CPU instead of the task failing. The image
still has to point Mesa at it (`LD_LIBRARY_PATH=/usr/lib/wsl/lib`,
`GALLIUM_DRIVER=d3d12`), as `examples/blender-render/render.sh` does only
when `libd3d12.so` is there. OptiX does not start in Docker Desktop
containers (Blender: error 7805) with or without the folder, so the probe
reports it as missing on WSL 2. Whether drawing works on a machine depends on
the driver, the toolkit and the image, so it is measured rather than
guessed: `pumasi gpu check --docker-run [--image IMAGE] [--wsl-libs]`
(`gpu::docker_check`) starts the image with every capability (and the
WSL folder, as graphics tasks get it), looks for
`nvidia-smi`, the NVIDIA EGL/GLX/Vulkan files, OptiX, `/dev/dxg` and
`libd3d12`, Mesa's `d3d12_dri.so`, and asks `eglinfo`/`vulkaninfo` (when
the image has them) which renderer they get, treating llvmpipe and
lavapipe as a failure. The answer is saved as `docker-gpu.json` in the
agent's data directory; the agent reads it (or `--gpu-graphics yes|no`)
at each Docker check and reports it in `ExecutorReport::gpu_graphics`.
The node gets the built-in label `gpu.graphics=true`, and jobs that ask
for `graphics` are refused by `Refusal::GpuGraphics` elsewhere.
`examples/blender-render` (Cycles and EEVEE, with an image built on
Ubuntu's Mesa) is checked on an RTX 3080 under Windows by hand.

### Compatibility

`PROTOCOL_VERSION` is 13: `TaskAssignment` gains `gpu_capabilities` at
the end (older agents ignore it, and graphics jobs only go to nodes that
reported `gpu_graphics`, which only protocol 13 agents do), and
`FromAgent::Executors` and `FromAgent::Image` are new (the control
plane refuses agents newer than itself, so an agent that sends them talks
to one that knows them). GPU jobs with capabilities go only to agents of
`REMOTE_PROTOCOL` (13) or later.
`JobSubmission` gains `queue_timeout_ms` and `gpu_capabilities` at the
end, which changes the stored schedules that embed it: layout 7 migrates
them (see Persistence). The admin protocol gains
`AdminOp::SetAccountPolicy` and new fields at the end of `ClusterStatus`,
`NodeView`, `JobView` and `QuotaView`, so the CLI and `pumasi ui` must
match the control plane's version, as before.

## Phase 16: the confidential tier

Jobs carry a `Tier` (`crates/proto/src/job.rs`). `open` runs anywhere.
`trusted` runs only on a *trusted host*: an owner machine (role `Owner`)
or a provider an admin trusts (`pumasi trust NODE`, the `trusted_nodes`
table; `Refusal::Untrusted` otherwise). `confidential` is a microVM job
(no GPUs, no network: `JobSubmission::validate`) that runs in a SEV-SNP
or TDX guest and is hidden from the node's owner. The rest of this
section is about that tier.

### Sealing

The control plane is the key broker. A job's key is
`blake3::derive_key("pumasi 2026 confidential job key v1", cluster key ||
job id)` (`confidential::job_key`), so every replica derives the same key
and nothing new is stored. `pumasi_guest::seal` derives the image key and
each task's key from it with HKDF-SHA256 and seals streams with
XChaCha20-Poly1305 in 64 KiB chunks (the STREAM construction: a random
19-byte prefix, a chunk counter and a last-chunk flag make each nonce; the
header, with its length field zeroed, and a caller's context are the
associated data, so chunks cannot be reordered, dropped or cut off, and a
stream of one kind or run cannot pass for another).

A confidential job always goes through the private image path:
`prepare_store` sets `private_image`, `want_images` asks only for `amd64`,
and the store worker pulls the image and replaces the plain collection
under the same tag with `config.sealed` (the image manifest with its
config, sealed with the image key) and `image.sealed` (the layers tar the
guest unpacks, sealed). Each task's input is sealed on demand, at most
four at a time (`StoreCmd::SealInput`, `confidential::seal_input`): the
worker opens the sealed config, builds the run spec as an agent would
(`vmdisk::run_spec`, shared with the agent), places the mounted datasets'
files, and writes the input tar (run spec, stdin, job and task files,
mounts) through a `SealWriter` with the task key into `input.sealed`,
tagged under the job's `in/` tags. Sealed inputs are kept in memory; after
a restart they are sealed again. `Need::confidential` holds a run back
with `Refusal::Sealing` until both are there.

### Placement and attestation

A node reports the TEEs it starts VMs in with `FromAgent::Tee` (protocol
14): `sev-snp`, `tdx`, or the test stand-in `test`, which counts only on a
control plane started with `--insecure-test-tee`. `refusal` sends a
confidential run only to protocol 14 agents with a usable TEE. `place`
gives the run a *lease* (node, TEE, a random 32-byte nonce, used flag) and
sends an assignment with the image, command, environment, files and
mounts left out: `TaskAssignment::confidential` names the TEE, the nonce,
the sealed image and input collections, the output disk's size and the
memory the VM needs on top of the task (the root file system, input and
output live in the guest's encrypted memory).

The agent fetches the two sealed files and boots QEMU with
`confidential-guest-support` (`sev-snp-guest` with `kernel-hashes=on`, or
`tdx-guest` with the host's quote generation socket) and OVMF built for
it, so the firmware measures the kernel, initramfs (with the guest init)
and command line. Its disks are the sealed image, the sealed input, an
output disk and a 1 MiB *attest disk* whose first sector holds the TEE and
nonce. The guest init (mode `sealed`) makes an X25519 key pair, asks the
kernel's TSM interface (`/sys/kernel/config/tsm/report`) for a report
whose 64 bytes of report data are `SHA-512("pumasi/attest/v1\0" || nonce
|| public key)`, and writes it to the attest disk at 4 KiB (with `O_DIRECT`,
so the host sees it). The agent passes it on as `FromAgent::Attest`.

`State::begin_attest` uses the lease up (one try per run): it must exist,
be this node's, for a run the node is running, and the evidence must be
from the TEE it was placed for. Off the state lock, `attest::Verifier`
checks it:

- SEV-SNP (`check_snp`): the VCEK comes from the report's extended
  certificate table, or from AMD's key distribution service by chip id
  and reported TCB (cached). It must chain to AMD's ARK and ASK for its
  generation (Milan, Genoa, Turin; built into the `sev` crate), its TCB
  and hardware id extensions must match the report, the report's ECDSA
  P-384 signature must check out with it, the guest policy must not allow
  debugging, and the report data must be this run's. The measurement is
  the report's `MEASUREMENT`.
- TDX (`check_tdx`): `dcap-qvl` checks the quote with collateral the
  control plane fetches from Intel's PCS (PCK CRL, TCB info and QE
  identity for the quote's FMSPC, Intel's root CRL; cached for six hours):
  the PCK chain to Intel's root, the QE report, the quote's signature and
  the TCB status. Only `UpToDate`, `SWHardeningNeeded` and the configuration
  statuses pass; the TD must not be debuggable, and its report data must
  be this run's. The measurement is SHA-384 of MRTD, RTMR1 and RTMR2.
- Test (`check_test`): only with `--insecure-test-tee`; the "measurement"
  is the guest init's SHA-384, so the trust flow is the same.

`finish_attest` records the measurement (`measurements` table: TEE,
node, agent version, vCPUs, first and last seen, count, details) and
releases the keys only if an admin trusts it (`pumasi confidential
trust`, at least 8 characters of its id): the image and task keys,
wrapped for the guest's public key (an ephemeral X25519 exchange, HKDF
bound to the nonce, XChaCha20-Poly1305). Anything else gets
`ToAgent::Keys` with the reason, which the agent writes back to the attest
disk; the guest then reports only that it failed. Each outcome is a
`confidential.*` event. Recorded SEV-SNP reports and TDX quotes, with
forgeries (another run's report data, flipped bytes, the wrong
generation's VCEK, a self-signed VCEK, an out-of-date platform), are unit
tests in `attest.rs`; the lease rules, replays, untrusted and changed
measurements are state tests.

### Results

With its keys, the guest unpacks the sealed layers into a tmpfs root,
reads the sealed input, runs the command and writes its output tar
through a `SealWriter` with the task key and the run's nonce as context.
The agent copies the sealed stream from the output disk and uploads it as
`output.sealed` (confidential runs always use the store for output). The
control plane checks the receipt against the report as the node sent it,
then opens the stream (`confidential::open_output`) and records the
guest's own outcome, stdout, stderr and files instead
(`State::on_report_opened`); with an output dataset, the opened files are
imported into the store. A sealed output that does not open (the wrong
key or nonce, or a changed byte) strikes the node and the run is done
again. A run with no sealed output failed before it had keys and can only
be an error. Live output is not sent for confidential runs.

### What it does not protect

The control plane holds every key, so it, its replicas, backups and the
admin ticket can read confidential jobs, and datasets in its store are
stored in the clear (members of the cluster can fetch a collection whose
hash they know). The node sees sizes, timings and memory use, and can
stop a run or withhold its result. Leases live in memory, so runs in
flight are done again after a restart or failover. The SEV-SNP check
does not enforce a minimum TCB beyond what AMD still certifies; RTMR0
(the TDX firmware's own configuration) is not pinned; there is no
encrypted scratch disk (tasks are limited by the VM's memory); NVIDIA
confidential computing (H100 and later) is not supported, so confidential
jobs have no GPUs.

## Phase 17: self-hosting 1.0

What an organization needs before it trusts the cluster with its people
and its data: knowing who did what, signing people in with the accounts
they already have, limits on whatever reaches the internet, and evidence
that the code holds up. The [threat model](threat-model.md) and the
[operations guide](operations.md) are part of this phase.

### Audit log

Every mutating admin call, every refusal, node joins, sign-ins and their
failures, secret reads, admin rotations, job expiry and control plane
starts append an `AuditEntry` to the `audit` table: sequence number, time,
actor (ticket name, role, iroh peer), action (`job.submit`,
`access.revoke`, `call.Status` for a refused read, ...), target, detail,
success, and two hashes. `hash = BLAKE3("pumasi/audit/v1\0" ||
postcard(entry without hash))` covers the previous entry's hash, so the
log is a chain (`pumasi_proto::audit`). `audit::describe` maps each
`AdminOp` to an action, or to nothing for reads; refused calls get one
from `refused_action`. Unknown secrets are refused before anything is
written, so strangers cannot add to the log. The tip (next sequence
number and last hash) is kept in memory and reloaded from the last row.

`AdminOp::AuditVerify` walks the whole chain, checks it ends at the tip,
and returns an `AuditHead` (cluster id, entry count, last sequence and
hash, time) signed with the cluster key over `"pumasi/audit-head/v1\0" ||
seq || hash || unix`. `pumasi audit verify --against head.json` checks
the signature of a head saved earlier and that the log still contains it
at that sequence number. `pumasi audit export` writes RFC 5424 syslog
(`<85>1 TIME HOST pumasi - audit [pumasi@32473 seq=".." action=".."]
{json}`, facility authpriv, severity notice or warning for failures) to
standard output, UDP, or TCP with octet counting (RFC 6587), resuming
from a state file.

### Admin secret rotation

`AdminOp::RotateAdminSecret` makes a new admin secret, stores it under
`meta.admin_secret`, swaps it in memory (`Inner::admin_secret` is behind a
mutex now), rewrites `admin.ticket`, and returns the new ticket once.
Access tickets and SSO sessions are separate secrets and keep working.

### SSO

Settings (`SsoConfig`: OIDC provider, LDAP directory, rules, session
length) live in `meta.sso`; secrets in them are `Hidden` (redacted in
`Debug` and never in views). Sign-in calls are the only admin calls
accepted without a secret (`AdminOp::is_sign_in`; clients send
`SignInTicket`s, which are admin tickets with a zero secret and their own
`pumasisignin` prefix). Each successful sign-in becomes an ordinary access
ticket named after the person (their verified email, else the subject or
LDAP user) with the most powerful role their rules give
(`sso::role_for`: admin > submitter > viewer), valid for the session
length; at most 10 sessions per person are kept. No matching rule, no
ticket.

- **OIDC browser flow.** `SsoStart { redirect_uri }` (the dashboard's
  `--public-url` + `/sso/callback`, HTTPS or loopback) fetches the
  issuer's discovery document (cached 1 hour), makes `state`, `nonce` and
  a PKCE verifier, and returns the authorization URL; the dashboard keeps
  `state` in a `SameSite=Lax` cookie scoped to `/sso`. `SsoFinish { state,
  code }` takes the pending login (10 minutes, used once, at most 1000),
  exchanges the code with the client secret, and checks the ID token with
  `jsonwebtoken` against the JWKS (fetched again for an unknown key id, at
  most once a minute):
  asymmetric algorithms only, `iss`, `aud`, `azp`, `exp` and `nonce`.
  Groups come from `--groups-claim`; emails count only when
  `email_verified`.
- **OIDC device flow** (RFC 8628) for the CLI: `SsoDeviceStart` asks the
  provider for a device code and returns the user code with a handle;
  `SsoDevicePoll { handle }` polls the token endpoint for the client,
  honouring `slow_down`, so the device code never leaves the control
  plane.
- **LDAP.** `LdapLogin { user, password }` binds as the service account,
  finds the user with the filter (`{user}` escaped per RFC 4515), binds
  as the user (empty passwords refused), and reads groups from
  `memberOf` or a group search. Five wrong passwords in five minutes lock
  that user out of Pumasi for the rest of the window; at most four binds
  run at once. LDAPS or StartTLS with the Mozilla roots; plain LDAP only
  to loopback.

The control plane makes these outbound calls itself, from the leader; the
runtime state (caches, pending logins) is per leader term.

### Request limits

`pumasi ui` gives every ticket a token bucket (120 requests, refilled at
20 per second; `429` with `Retry-After`) and at most 8 concurrent
`?wait=` polls, and every client address a sign-in bucket (10, then 10 a
minute). Bodies are capped per route: 1 MiB by default, 32 MiB for
`/api/v1/op`, `--max-upload` only for job submissions and file store
uploads. The session cookie is `Secure` when the dashboard's public URL
is HTTPS.

### Job retention

Jobs, their tasks (with stdout, stderr and small outputs) and their
modules stayed in memory and in `state.redb` forever. Every 10 minutes the
leader deletes up to 2000 finished jobs submitted more than `--keep-jobs`
ago (30 days by default; 0 keeps everything), skipping jobs a waiting job
depends on, jobs with earnings on hold, and jobs whose outputs are still
being stored (`retention.rs`). Their rows go in one batch with the
modules and file bundles no remaining job uses; receipts, holds, the
ledger and the audit log stay. One `jobs.expire` audit entry records each
sweep.

### Supply chain, fuzzing, soak

- `deny.toml` (advisories, licenses, sources, wildcards; every workspace
  crate is `publish = false`) and `.cargo/audit.toml`, both run in CI's
  `supply-chain` job. Each ignored advisory has its reason.
- `fuzz/` is a cargo-fuzz crate outside the workspace with ten targets:
  `admin_wire`, `agent_wire`, `tickets`, `config_files`, `sealed_stream`
  (also checks that any flipped byte of a sealed stream is detected),
  `attestation`, `receipt`, `guest_output`, `audit_sso`,
  `release_binary`. CI's `fuzz` job runs each for 60 seconds.
- `scripts/soak.sh` (CI's `soak` job runs it for 10 minutes; the Long
  checks workflow, `.github/workflows/long-checks.yml`, for 5h20m on
  Linux and macOS every Sunday and before a release, with 20 minutes per
  fuzz target).
- `scripts/sso-e2e.sh` (CI's `sso-e2e` job): the OIDC browser and device
  flows against Keycloak and LDAP against OpenLDAP, in Docker, with the
  realm and directory in `scripts/sso-e2e/`. It found that Keycloak's
  "PKCE Method" client setting also demands PKCE on the device flow, so
  operations.md says to leave it empty.
- CodeQL (`.github/workflows/codeql.yml`) for Rust and the workflows.

### Compatibility

Protocol stays 14: agents see nothing new. Admin ops and responses are
appended at the end of their enums, so older CLIs keep working against
this control plane (and get an unknown-response error for the new
calls). Storage layout stays 7.

## Phase 20: issues from real use (1.4)

Five issues filed from the home cluster and from cloud sessions using it
over the HTTP API. Nothing here changes what a job is or where it runs.

### Service options

Before 1.4 a service's options were its command line, inside the unit
file, the plist or the Windows service's arguments: changing one meant
`service install` again with every option, and nothing showed what a
service ran with. Now the definition is the same on every OS, `pumasi
--home H service run --role R`, and the options are in a file in the
home: `agent.toml`, `control-plane.toml` or `ui.toml`, holding `options =
["--allow-docker", ...]` (mode 0600, owned by the home's owner). `service
run` reads the file and runs the role's command with them, so the file is
the only place they are.

`pumasi service set [ROLE] -- CHANGES` reads the current options (from
the file, or from the definition of a service installed by an older
release), merges the changes, parses the result with the role's real
clap command (so a wrong option is refused before anything is written),
writes the file, rewrites an older definition in the new form, and
restarts the service: `systemctl restart`, `launchctl kickstart -k`, or
stop and start through the Windows service manager. The merge works on
the command's own argument definitions: `--NAME [VALUE]` replaces a
single-valued option and adds to a repeatable one, `--no-NAME` removes
`--NAME`, and a pair such as `--auto-upgrade`/`--no-auto-upgrade`
replaces each other. `--home` is not an option of the service.
`service status` prints the options and where they are, hiding the value
of `--admin`. An older definition keeps working until its first `service
set`; a service in the new form needs a 1.4 binary (`service run` on
Unix is new), which is the one thing to know before rolling a machine
back.

### Account policies over HTTP and in the dashboard

`GET` and `PATCH /api/v1/accounts/{name}/policy` live in `pumasi ui`
(`dashboard/src/accounts.rs`), not in the control plane: a PATCH reads
the account (`Quotas`), applies a `PolicyPatch` and a quota patch, and
sends `SetAccountPolicy` and `SetQuota` only for what changed, so a 1.3
control plane serves it too. `PolicyPatch` (proto) is shared by the API,
the CLI's `--add-images`/`--remove-images` family and the dashboard's
Accounts page: a list is replaced, or entries are added and removed;
adding what is there and removing what is not change nothing, and
removing the last entry of `images` or `executors` is refused because an
empty list means "any". The JSON is flat and what GET answers can be sent
back; unknown fields are refused. Two admins patching the same account at
the same moment can still overwrite each other (the control plane has no
compare-and-set for policies); the window is one request.

### What a submitter can find out

`GET /api/v1/whoami` adds the account's policy, quota and use for a
submitter ticket (`Quotas` already answers a submitter with its own
account). `POST /api/v1/jobs?validate=1` builds the same `JobSubmission`
a real submission would and sends `AdminOp::CheckJob`: the control plane
runs `check_job`, which is the first half of `submit` (role, policy,
quotas, storage for the upload, dependencies, the job's own validation)
without creating anything, and answers the account, the task count, the
nodes that would start a task now and, when there are none, why the job
would wait. Errors go through the same mapping as a submission, so a
refusal is the same status and text. `capacity` skips nodes the policy
rules out: executors it does not list, and GPUs when `max_gpus_per_task`
is 0.

### Task times and node names

A task has five times. The control plane measures `queued_ms`: each queue
item carries the instant it became runnable (submitted, dependencies
done, or the run before it failed or was preempted), and placing it
records that wait as the task's (a task that runs again shows the wait and
the times of its last run). The node measures the rest and only it can:
`fetch_ms` (mounts and large inputs from the file store), `pull_ms`
(image pull, or building a microVM disk; 0 when the node had it) and
`upload_ms` (output to the file store). They travel as a `ReportTail`
after the `FromAgent::Report` message in the same frame
(`wire::write_msg_tail`): postcard ignores bytes after a message, so a
1.3 control plane reads the report as before, and a 1.3 agent sends no
tail and its tasks read 0. `run_ms` is the task's `wall_ms`.

Billing follows from that: the receipt has always billed `wall_ms`, and
for Docker it used to start before the pull. Now Docker's clock starts
when the container is created, as the microVM's already did, so a cold
image costs the same as a cached one and `wall_ms` means the same thing
for every executor.

`AdminOp::TaskDetails` answers one `TaskDetail` per task (the times and
`node_name`, the node's name when asked) instead of widening `TaskView`,
which is stored in snapshots and decoded by older clients. The API merges
them into each task of `GET /api/v1/jobs/{id}`; `pumasi job` and the
dashboard ask for them and show what they get, and against a 1.3 control
plane they show what they did before.

### Compatibility

Protocol stays 14 and storage layout stays 7. The new table `task_times`
comes last. `AdminOp::TaskDetails` and `CheckJob` and their responses are
appended to their enums: a 1.3 control plane closes the stream on them,
which the 1.4 CLI and dashboard treat as "no details"; `?validate=1`
against a 1.3 control plane is an error. Upgrade the control plane
first, as always.

## Phase 21: machines that sleep, and `executor = "image"` (1.5)

Home machines sleep. Before 1.5 a sleeping node went offline after the
node timeout and its tasks started again elsewhere after that; nothing
could wake it for waiting work; and a node without Docker took no image
job even though the same image runs there in a microVM.

### Staying awake and saying goodbye

`crates/agent/src/power` has one backend per OS behind `PowerBackend`
(`stay_awake`, `watch`):

| OS | Blocker | Sleep and wake events |
| --- | --- | --- |
| macOS | IOKit assertion `PreventUserIdleSystemSleep` | `IORegisterForSystemPower` on its own run loop thread; sleep is acknowledged with `IOAllowPowerChange` |
| Windows | `PowerCreateRequest` + `PowerRequestSystemRequired` | `PowerRegisterSuspendResumeNotification` (`PBT_APMSUSPEND`, `PBT_APMRESUMEAUTOMATIC`) |
| Linux | `systemd-inhibit --what=sleep --mode=block` | logind's `PrepareForSleep` signal, held back with a `delay` inhibitor |

The blocker is held from the first running task until 30 seconds after
the last (so a queue of short tasks does not flap). It stops the idle
timer only: closing the lid or choosing Sleep still sleeps the machine,
which is then the second case.

When the OS announces sleep, the agent sends `FromAgent::Sleeping` and
holds the OS back until the control plane has closed the connection, at
most 2.5 seconds. The control plane (`State::on_sleeping`) takes the
node's runs back with the same path as a drain (no attempt is counted,
`preempted` is), marks the node `asleep`, writes a `node.asleep` event
instead of `node.offline`, and the `node_offline` alert rule skips it.
The record (`asleep since`, the agent's power report) is kept in the
`meta` table under `node_power`, so a restarted control plane still knows
who is asleep. After the wake event the agent reconnects to the same
replica without the usual backoff.

`--on-pause requeue` uses the same path: when the agent reports that it
paused (battery, input, hours), the control plane moves its runs.

### Wake-on-LAN

Each agent reports its LAN cards (name, MAC, IPv4 address and prefix,
whether it is Wi-Fi; virtual switches, tunnels and loopback are left
out), whether it holds the blocker, whether it will say goodbye, and
whether its owner opted in with `--wake-on-lan`.

A magic packet is six `0xff` bytes and the MAC sixteen times, sent to UDP
port 9 on the subnet's broadcast address and on 255.255.255.255, three
times. Routers do not forward it, so it has to come from the node's own
LAN: the control plane sends it itself when one of its cards is on that
subnet, and asks up to two online agents there (`ToAgent::Wake`, the
owner's machines first).

`State::tick_wake` looks at the first 256 queued runs. A run that an
online node would take now is left to the scheduler. A run that online
nodes would take if they were not busy waits `--wake-after` (10 minutes
by default; `never` turns this case off). A run that no online node can
take (selector, executor, GPU, memory) wakes a sleeping node that fits it
at once. One node is woken per run, the account's own machines first.
The packet is sent again after 60 seconds, doubling up to 15 minutes; the
third packet without the node coming back writes a `node.wake_failed`
warning. Only nodes that said goodbye are woken automatically (a machine
that was shut down or lost power is not asleep as far as the cluster
knows); `pumasi node wake`, the dashboard button and
`POST /api/v1/nodes/NODE/wake` send the packet for any offline node that
opted in.

### Idle time under a Windows service

A service runs in session 0 and sees no keyboard or mouse. The agent
service (LocalSystem) starts `pumasi idle-helper` in each signed-in
session with that user's token (`WTSQueryUserToken`,
`CreateProcessAsUserW`, no window) and reads the session's idle time
from the helper's standard output through an anonymous pipe, every two
seconds. The machine's idle time is the smallest of the sessions'; with
nobody signed in it is idle. The roadmap planned a scheduled task and a
named pipe; starting the helper from the service needs no setup step, no
pipe name another program could take first, and nothing to remove on
uninstall.

### `executor = "image"`

`Executor::Image` is a kind of job, not of run. The scheduler picks per
placement (`State::run_as`): Docker when the node offers Docker, a
microVM when it offers only that. The assignment the agent gets names
the concrete executor, so agents need nothing new, and the receipt and
the price are the concrete executor's. What ran is kept per task in the
table `task_exec` and answered by `AdminOp::TaskExecutors`.

A job that needs what only one of the two has is settled at submission:
the confidential tier runs as a microVM, and `gpu.capabilities` (driver
capabilities for drawing) as Docker. An account policy that allows only
one of `docker` and `microvm` narrows an image job to that one; a policy
that allows neither refuses it.

### Compatibility

Protocol stays 14 and storage layout stays 7. Instead of a protocol
bump, which would make 1.4 and 1.5 refuse each other during a rollout,
the two sides tell each other a minor number in bytes after the hello
and the welcome frame's message (a peer that does not know them ignores
trailing bytes). `Sleeping`, the power report and `Wake` are only sent
to a peer whose minor has them: a 1.5 agent with a 1.4 control plane
behaves like a 1.4 agent (but still keeps its machine awake), and a 1.4
agent in a 1.5 cluster is simply never asleep and never asked to send a
packet. `NodeView` and `TaskDetail` are unchanged; the new data comes
through `AdminOp::NodePower`, `TaskExecutors` and `WakeNode`, appended
to their enums. A CLI or dashboard older than 1.5 cannot show an image
job (it does not know the executor's name): upgrade them with the
control plane.

Not covered: Wake-on-LAN over Wi-Fi or across subnets, waking a machine
the cluster never saw go to sleep without a person asking, and stopping
a lid-close sleep.

## Phase 22: monitoring everywhere (1.6)

Release 1.6 fills the monitoring gaps the home cluster ran into: microVM
output that only came at the end, GPUs other than NVIDIA and AMD on
Linux without metrics, Windows without temperatures, a 10 s tier lost on
every restart, no idea of the network between nodes, and alerts that
could only be on or off for the whole cluster.

### Live microVM output

Firecracker has no virtio console, so the guest uses the console every
backend already has (the serial port, or `hvc0` under vz). With
`RunSpec::live` the guest init gives the task pipes instead of the output
files, and its `pump` loop (100 ms `poll`) copies what comes to the files
as before and also writes the first `LIVE_MAX_BYTES` (1 MiB) of each
stream to the console as lines of at most 3 KiB of data:

    \x1epumasi-out <stream> <offset> <base64> <fnv1a-32 hex>

The agent's `LiveTail` reads the console log every 200 ms while the task
runs (`console.log`, or QEMU's `serial.log` on Windows), skips everything
that is not a frame (kernel messages, the guest's own log), checks the
checksum and pushes the bytes into the same `LiveOutput` that Docker and
WASM runs use. The offsets keep the live copy a prefix of the real
output: a frame that does not start where the last one ended (a line the
console lost or mangled) stops that stream's live copy, and the rest
comes with the result as before. The result itself still comes from the
output disk, so the console is never trusted for more than a preview.
The control plane reports `LogChunk::live` for microVM runs on agents of
minor 2 or later.

### GPU and temperature metrics

`agent/src/gpu/usage.rs` measures what NVML does not. On Linux, DRM
fdinfo: every DRM driver (i915, xe, amdgpu, nouveau, ...) prints engine
time per client in `/proc/PID/fdinfo`; the sampler sums the clients of
each device (`drm-pdev`) and reports the busiest engine between two
samples: busy nanoseconds over wall time and engine instances (i915,
amdgpu), or busy cycles over total cycles (xe), with resident memory. It sees only processes the
agent may read, so an agent running as an ordinary user misses other
users' work. AMD keeps the sysfs path (`gpu_busy_percent`, VRAM) where
it exists. On macOS, the `PerformanceStatistics` dictionary of each
`IOAccelerator` in the I/O registry (`Device Utilization %` or `GPU
Activity(%)`, `vramUsedBytes` or `In use system memory`), matched to the
listed GPUs by vendor in order, through IOKit and CoreFoundation
directly. On Windows, the PDH
counters `\GPU Engine(*)\Utilization Percentage` (each engine summed
over processes, the busiest engine counts) and `\GPU Adapter Memory(*)\Dedicated
Usage`, whose instance names carry the adapter LUID; DXGI maps LUIDs to
adapters, and adapters NVML does not list (not the software adapter)
are listed as GPUs, so an Intel or AMD GPU on Windows shows up at all. WebGPU uses the
same devices, so its adapters report through these paths.

Windows temperatures come from WMI on a thread of its own
(`pumasi-wmi`, COM initialized once there, read every 10 s):
`MSAcpi_ThermalZoneTemperature` in `root\WMI` and, when
LibreHardwareMonitor runs with its WMI provider, its `Sensor` class in
`root\LibreHardwareMonitor` (CPU and GPU temperatures). sysinfo's own
WMI reads are not safe across threads, which is why Windows had none. 1.17 adds the thermal zone counters, Open Hardware Monitor and HWiNFO
([phase 33](#phase-33-windows-117)).

### The network between nodes

Agents of minor 2 accept `pumasi/probe/0` (`agent/src/probe.rs`). The
prober opens one stream, sends a header (round trips, bytes), times five
8-byte echoes (the fastest counts), then writes the bytes and times until
the other side answers with the count. The server takes one probe at a
time, 4 MiB at most per probe and 16 MiB a minute in all, and a whole
probe has 25 s.

The control plane (`cluster/src/net.rs`) asks for one probe at a time
(`ToAgent::Probe { node, addr, bytes }`, `addr` from the file store
report) every `--net-probe-every` (20 s): the pair of online, awake
minor-2 agents measured longest ago, never-measured pairs first. With
five nodes that measures each of the 20 directions every 7 minutes for
under 60 KB/s across the cluster. A probe without an answer in 30 s is
recorded as failed. The last result per direction is kept in memory,
written to `meta.net_links` every minute and at shutdown, and returned
by `AdminOp::Net` (`pumasi net`, `GET /api/v1/net`, the node list in the
dashboard). `datasets::peers_for` orders the caches a node fetches from
by what they hold, then by the round trip between the two nodes (either
direction), unmeasured last.

### Alerts

`AlertTuning` (in `meta.alert_tuning`, `AdminOp::SetAlertTuning`) adds
`repeat_secs` (send a firing alert's notice again this often, at least a
minute), `resolved` (whether a cleared alert sends a notice; on by
default) and up to 64 overrides: a selector and its own node-offline,
disk and temperature thresholds (`Some(None)` turns the rule off for
those nodes). Overrides that name nodes (`name=`) win over label ones;
otherwise the first match counts. Silences (`meta.alert_silences`, at
most 256) have a rule or every rule, a selector or every subject, an
end, a comment and who made them; an alert they cover still fires and
is recorded (`alert.firing ... (silenced)`), but sends no notice until
the silence ends, when its notice goes out if it still fires. A resolved
notice is sent only for alerts whose firing notice went out. Ended
silences are pruned every second. `alert.silenced` and
`alert.unsilenced` are events, and the audit log has `alerts.tune`,
`alerts.silence` and `alerts.unsilence`.

### Compatibility

Protocol stays 14 and storage layout stays 7; the minor goes to 2
(`MONITOR_MINOR`). `ToAgent::Probe` goes only to minor-2 agents, and an
older agent's microVM runs keep `live: false`. A 1.6 agent with a 1.5
control plane streams nothing extra (the run spec says whether to) and
is never asked to probe. `AlertPolicy`, `AlertsView` and `ApplySpec` are
unchanged, because an older CLI or dashboard could not decode a longer
`AlertsView` it does not expect at the end of a response it builds
(postcard is not self-describing): the new data comes through
`AdminOp::AlertTuning`, `SetAlertTuning`, `Silence`, `Unsilence` and
`Net`, appended to the enum. For the same reason overrides and silences
are not in `cluster.toml` yet.

## Phase 23: the dashboard changes settings (1.7)

Release 1.7 makes `pumasi ui` a place to run the cluster from, not only
to watch it: sign-ins that outlive the process, forms for what was
read-only, a node's availability changed from the browser, canary
rollouts, streaming charts and a layout that works on a phone.

### Sessions in the control plane's state

Before 1.7 a browser's session lived in the `pumasi ui` process, so the
one-button upgrade (which restarts it) signed everyone out. Now the
dashboard signs a browser in by calling `AdminOp::StartSession` with the
ticket it was given; the control plane (`cluster/src/sessions.rs`) makes
a new 32-byte secret and keeps only its hash (`session_hash`: BLAKE3 with
a domain prefix), the parent ticket's secret, the browser's label
("Chrome on Windows · 10.0.0.2"), and when it was made and last used, in
the `ui_sessions` table. Every admin call resolves its secret as a ticket
first and as a session second; a session acts with its parent's name and
role, so roles, policies and the audit log need nothing new. The cookie
holds the session's secret (base32), and the CSRF token is derived from
it (`blake3::derive_key("pumasi ui csrf v1", secret)`), so any `pumasi ui`
in front of the cluster, restarted or not, knows both. The dashboard
caches who a cookie is for 30 seconds and keeps using that answer while
the control plane is unreachable.

A session ends after 12 hours unused (`SESSION_IDLE_SECS`), when revoked
(Settings, `pumasi access sessions --revoke`, `DELETE /api/v1/sessions/ID`),
when its browser signs out (`EndSession`), or when its ticket is revoked,
expires or, for the cluster's admin ticket, is rotated (`tick_sessions`
checks every parent each 10 ticks). Last-used times are written at most
every 5 minutes and at shutdown, so a busy dashboard does not write the
state on every click; sessions reach control plane replicas through Raft
with the rest of the state. At most `MAX_SESSIONS` (10,000) are kept, the
least recently used going first. A session cannot start another session,
and a non-admin lists and revokes only its own ticket's sessions. A
control plane older than 1.7 closes the stream on the unknown op, and the
dashboard falls back to sessions in its own memory as before.

### Forms for what was read-only

The Events page edits the alert rules (each threshold as text, `off` or
empty to turn it off) with the repeat interval and resolved notices of
1.6, and adds and removes webhooks; Prices edits the rates, storage
prices, ledger mode, hold, check rate and strikes (`SetPolicy`,
`SetStoragePolicy`); a new Schedules page adds or replaces a cron
schedule from a job.toml and its files (the same upload code as job
submission, inputs up to 16 MiB kept with the schedule), runs one now and
removes one. Settings lists the browsers signed in and, for admins, a
`cluster.toml` editor prefilled with every node's labels, taints and
cordon and the alert rules: Preview sends `ApplySpec` with `dry_run` and
shows the change lines, Apply applies them. The editor refuses schedules
(they name job files, which would be read on the dashboard's machine) and
webhook `url_env` (the dashboard's environment), and never prunes, since
the text need not list every schedule and webhook; `pumasi apply` keeps
doing all three. Each form posts with htmx and the CSRF header and
answers in the flash area; the control plane checks roles as for the CLI.

### A node's availability from the browser

`NodeSettings` (slots, CPU share, AC power only, idle minutes, hours) are
the options of `pumasi agent start` that phase 20's service options file
(`agent.toml`) keeps. An agent of minor 3 (`SETTINGS_MINOR`) reports them
after the welcome (`FromAgent::Settings`) with the file it keeps them in,
or none when it was started by hand. `SetNodeSettings` reaches the agent
as `ToAgent::Settings`; the CLI's `SettingsHook` merges them into
`agent.toml` the way `pumasi service set agent -- --slots 2` does
(`--no-NAME` for what is unset, then checks the result parses), and the
agent reports `restarting`, pauses itself ("restarting with new settings
once its tasks end") and, when no task runs, exits with
`AgentExit::Reconfigured`: on Unix it executes itself again (`service run`
reads the file anew), on Windows it returns the service's restart code.
The control plane waits up to 20 seconds for the agent's answer and
records a `node.settings` event; offline agents, agents older than 1.7
and agents started by hand are refused with the reason. `pumasi node set
NODE --slots 2 --hours 22:00-07:00` does the same from the CLI.

### Canary rollouts

`pumasi upgrade rollout|latest --canary NODE|SELECTOR` (and the Upgrade
panel's checkboxes, and `canary` in `POST /api/v1/upgrade`) attach a
`CanarySpec` (nodes, soak time, tasks per canary, hold) to the rollout.
The control plane (`cluster/src/canary.rs`) keeps a `CanaryRecord` in the
meta key `rollout_canary`, tied to the rollout's binaries, and
`drive_rollout` offers the release only to the canaries; the other nodes
show as Waiting. A canary passes once it is back online on the new binary,
has finished `min_tasks` runs there without a node error, and the soak has
passed since the last canary came back; then the canary is promoted
(event `rollout.promoted`) and every node follows as in a plain rollout,
unless `hold` waits for `pumasi upgrade promote`. A canary that fails to
install the release or reports a node error (`Outcome::Error`, not a
program's non-zero exit) halts the rollout (`rollout.halted`); only an
admin moves it on: `pumasi upgrade promote NODE...` (or the panel's
"Upgrade checked next") adds nodes to the canaries, `promote` without
nodes promotes, and `pumasi upgrade cancel` ends the rollout. A canary
naming no node, or every node, is refused.

### Streaming charts and phones

A node's charts now come over server-sent events (`/nodes/ID/charts`):
the dashboard polls the control plane's metrics every 2 seconds and sends
the charts' HTML when a new sample arrives, and `app.js` swaps it in.
Under 720 px wide, forms stack in one column, inputs are 16 px (no zoom
on focus), the navigation scrolls sideways and tables scroll in their own
box; Playwright checks that no page scrolls sideways at 390 px.

### API

`GET /api/v1/sessions`, `DELETE /api/v1/sessions/{id}`, `GET`/`PUT
/api/v1/nodes/{node}/settings`, `POST /api/v1/apply` (a `cluster.toml`
with the editor's limits), `GET /api/v1/upgrade/canary` and `POST
/api/v1/upgrade/canary/promote`; `POST /api/v1/upgrade` takes `canary`,
`canary_soak`, `canary_tasks` and `canary_hold`.

## Phase 24: the file store on several machines (1.8)

Release 1.8 ends the file store's single full copy on the control
plane's disk: dataset versions are kept on several copies (control plane
replicas and owner nodes labelled for storage), writes wait for them,
damage is found by scrubbing and repaired from the other copies, and
`pumasi ui` speaks enough of the S3 API for `aws s3`, rclone and boto3.

### Copies and where they go

A dataset version is wanted on `factor` copies (`DEFAULT_REPLICAS`, 2,
or the cluster's `replication_default`, or the dataset's own number in
the `ds_replication` table; 1 to 9). Every control plane replica counts
as one: the leader keeps every version, and followers mirror the
leader's store. The rest are node replicas (`cluster/src/replicas.rs`).
A storage node is an owner node (trusted, not a provider) with the
`storage` label, whose value is the most it keeps (`storage=200G`;
`yes`, `true`, `on` or empty: up to 90% of its disk), running an agent
that speaks protocol minor 4 (`REPLICA_MINOR`). Its room is the quota
less what is placed on it, never leaving less than 1 GiB free on its
disk (the latest metrics sample); without a quota, it keeps 10% of the
disk free.

Every 500 ms the leader plans (`tick_replicas`): for each wanted version
(the latest of each dataset, and older versions too: every version
counts), it counts copies (control planes that have it, plus node
replicas that are held, on a storage node that is online or offline for
less than `--replica-repair-after`, default 6 hours) and places the
missing ones on the candidates with the most room that do not have one;
it drops replicas of versions nobody wants any more and of nodes that are
no longer storage nodes, and extra copies (keeping held ones on online
nodes). Placements are records `(root, node) -> {size, state, since}` in
the `replicas` table, replicated by Raft with the rest of the state, so a
new leader carries on where the old one stopped.

A node learns its list from `ToAgent::Hold { roots, sources }` (the whole
list each time it changes, with nodes that hold them as fetch sources):
it tags each root `replica/<hash>` so garbage collection keeps it, untags
the rest, and fetches what it lacks one collection at a time from the
sources and then the control plane, resuming partial data
(`agent/src/store.rs`, `replica_loop`). It answers with `FromAgent::Held`
(the roots it has whole, and why the others failed), which turns
`Copying` into `Held`. Tasks' mounts fetch from replica holders too.

### Writes on enough copies

`StoreCommit` and `S3Commit` (and a job's output dataset) answer once the
new version is on as many copies as there can be (`wait_copies`): the
leader tags it, asks every follower to mirror now (`RaftReq::Mirror`
answers with the number of collections it fetched), then waits until the
copies reach the number the planner can place (storage nodes with room
count; full or missing ones do not), for up to 5 minutes
(`replica_ack_timeout`), after which it is acknowledged anyway with a
warning, so a write is not refused for a storage node that is slow. Before 1.8 followers caught up every 30 seconds, and a version
written just before a failover could be missing on the new leader.

Release binaries uploaded for a rollout (`rollout_files`) reach the
followers too: their mirror loop asks the leader for its list
(`RaftReq::Releases`) and fetches what it lacks in 4 MiB chunks
(`ReleaseChunk`), checking each file's SHA-256, and prunes the rest, so
`pumasi upgrade` keeps working after a failover.

### The leader's own store

If the leader lacks a version it should have (its `blobs` directory was
lost, emptied, or restored from an old backup), the replica worker
fetches it from node replicas every minute (`repair_leader`), raising
`store.repaired` (info) when done and `store.missing` (critical) when no
node has a copy. Moving `blobs` aside and restarting is how damage in the
control plane's store is repaired.

### Scrubs

Every `--scrub-every` (7 days), and on `AdminOp::Scrub`, every store is
read back and checked against its BLAKE3 tree: the leader's
(`blobs::verify`, a validated bao export of every blob of every
collection) and each storage node's (`ToAgent::Scrub`; the report rides
on `Held`). A node quarantines a damaged replica: it drops its tag and
leaves it for 90 seconds so garbage collection can delete the bad data,
reports it as not held, and fetches it again; the leader plans the copy
elsewhere meanwhile if needed. Damage in the leader's own store is
reported only (`store.damaged`, critical). Results show in `pumasi store
replicas`, the Storage page and the events (`store.scrub`).

### The S3 gateway

`pumasi ui` serves `/s3` (`dashboard/src/s3/`), path-style only (with
`--api-only` too). Buckets are datasets and objects are the files of the
latest version. The control plane holds every key's secret (`s3_keys`
table: id `PUMA` + 16 base32 characters, a 40-character secret, the
parent ticket's secret, a label); a key acts as its parent ticket and
ends with it. The gateway never sees secrets: for each request it builds
the canonical request and string to sign itself (`sigv4.rs`: the
`Authorization` header or a presigned query, up to 7 days) and calls
`AdminOp::S3Auth` with its own ticket. The control plane checks the
scope, the time (15 minutes, or the presigned lifetime) and the
signature, and answers with a credential secret that acts as the parent
ticket for 5 minutes (resolved in `admin_call` after tickets and
sessions; it cannot manage keys) and the day's signing key. With that
key the gateway checks the same key's next requests for 4 minutes
itself, and the chunk signatures of streamed uploads (`chunked.rs`:
`STREAMING-AWS4-HMAC-SHA256-PAYLOAD`, with or without trailers, and
`STREAMING-UNSIGNED-PAYLOAD-TRAILER`). Bodies are checked against
`x-amz-content-sha256`, `Content-MD5` and CRC32 and SHA-256 checksums in
headers or trailers (other checksum algorithms are accepted unchecked).

Reads ask `AdminOp::StoreFiles` for the version's files and what the
gateway recorded about them (`s3_meta` table: MD5 ETag, content type,
`x-amz-meta-*`, modification time, valid while the file's hash is the
same), cached 2 seconds per key and bucket; a GET fetches only the
blocks its range covers into the gateway's own store (a temporary
directory, garbage collected; what it read is kept 10 minutes). Files
written otherwise have an ETag made from their BLAKE3 hash, shaped like
a multipart ETag (`<hex>-1`) so clients do not take it for an MD5.

Writes stream the body into the gateway's store, then build the new
collection from the version's files and the change, push what the
control plane lacks (the root first, so it can tell which files it
already has) and commit with `S3Commit { base }`, which fails with a
conflict if another write made a version meanwhile (the gateway retries).
Writes to one bucket that arrive while one is committed are committed
together. S3 buckets have no versions, so a gateway write removes the
version the gateway's previous write made (`s3_versions` table);
versions made by `store put` or jobs stay. A key that would be both a
file and a folder is refused, since a dataset is a file tree. Multipart
parts live in the gateway's store until completed (24 hours at most),
and are joined into one blob there; the ETag is the MD5 of the parts'
MD5s with `-N`. Objects are served with `Content-Security-Policy:
default-src 'none'; sandbox`, so an HTML object cannot run scripts on
the dashboard's origin.

### Compatibility

Protocol 14, minor 4: `Hold`, `Scrub` and `Held` go only to agents that
announced minor 4, so 1.7 agents keep working and are not storage nodes.
New admin ops and responses are appended. The stored state's layout (7)
is unchanged; the new tables (`replicas`, `ds_replication`, `s3_keys`,
`s3_meta`, `s3_versions`) are created empty. A 1.7 follower does
not understand `Mirror` or the release list: a write is then acknowledged
without it (it catches up within 30 seconds as before) and release
binaries stay on the leader, so upgrade every control plane.

## Phase 25: scheduling (1.9)

Release 1.9 adds to the scheduler what a job says about where its tasks
go and how they move: gangs, spreading and affinity between jobs, CPU and
memory quotas (also on the nodes a label picks), checkpoints that survive
preemption, drain, pauses and sleep, and cron schedules in a time zone.
The new logic lives in `cluster/src/sched.rs`; the types, job.toml fields
and their checks in `proto/src/sched.rs`.

### Placement

A job's `Placement` (`gang`, `spread`, `near`, `away`, `by`, `checkpoint`)
comes from job.toml and is checked with the submission (at most 16 jobs
named, a grace period of 10 minutes at most, no checkpoints for microVM,
confidential or deterministic jobs; an image job that checkpoints runs on
Docker). It is kept beside the job's metadata (`job_place`) and the
scheduler's `Need` carries what it implies for one run (`PlaceNeed`):
the job's runs per spread group, and the groups (`Domain::of`: the node,
or the values of a label key) where the named jobs run now. A node a
placement rules out is refused with a reason (`NoLabel`, `Spread`,
`NotNear`, `Away`, `LabelQuota`), which `pumasi job` and the job page show
as the job's `waiting` line.

`best_node` picks among the nodes that fit: the emptiest spread group
first, then the run's own (or, for check runs, trusted) machines, then
the most free slots. Affinity only looks at jobs of the same account, by
name or id, and only at runs that are running (a queued job attracts
nothing).

### Gangs

The queue walk pulls every queued run of a gang job together
(`place_gang`) and plans them on a copy of the usage and of each node's
room (`Room`: slots and GPUs freed by stopping runs, taken by runs
planned before). When free room is short it plans preemption for the
rest (`plan_preempt` with the runs already chosen), and when any victim
stops with a grace period, or runs are already stopping there, the gang
waits for them instead of starting part of itself. Either every run is
placed or none is. When a run of a gang goes back to the queue (moved, or
retried after a failure), its running mates are stopped too
(`stop_gang_mates`), gently when they checkpoint, so the gang starts
again together; mates that already finished stay finished.

### CPU and memory quotas

`ResourceQuota` adds whole CPUs and memory to an account's slot, GPU and
CU limits, plus `LabelQuota`s: a selector and the slots, CPUs, memory and
GPUs the account may hold on the nodes it matches. A run holds what it
asks for: one CPU for WASM, `vcpus(cpu_millis)` for images, its memory
limit, its GPUs. `usage()` sums the runs on every node, by account and by
(node, account); `within_quota` checks the account totals and
`label_quota_refusal` the label quotas of the node being considered.
Runs being cancelled or stopped keep counting until their node reports,
as they keep their slot. The quotas are set with `AdminOp::SetResources`
(`pumasi quota --cpus --memory --label-quota`, the Accounts page, `PUT
/api/v1/accounts/NAME/resources`, or `cpus`, `memory` and
`label_quotas` in cluster.toml, where an account listed without them has
none).

### Checkpoints

A run of a checkpointing job gets `TaskAssignment::checkpoint`: its
grace period and its last checkpoint (`restore`, a collection in the file
store), plus `PUMASI_CHECKPOINT=/checkpoint` in its environment. The
agent puts the checkpoint (or an empty directory) at `/checkpoint`:
`docker cp` into the container (mode 0777, so any user writes), or a
preopened WASI directory.

When such a run has to move (preemption, drain, `--on-pause requeue`, a
gang mate moving), `evict` sends `ToAgent::Stop` with the grace period
instead of `Cancel`, and the run stays in the node's `running` and
`stopping` maps, keeping its slot and GPUs, so nothing else lands on
them. The agent's executor sends Docker containers SIGTERM (`docker kill
--signal TERM`, passed on by `--init`) and kills them when the grace
period is over; a WASM run cannot catch a signal and is stopped at once.
Then the agent copies `/checkpoint` out, pushes it to the file store like
an output, and answers `FromAgent::Stopped` instead of a report. The
control plane checks the collection is complete in its store (as for
stored outputs), tags it `ckpt/<job>/<index>`, records it in
`checkpoints`, frees the slot and puts the task back in the queue
without counting an attempt. A run that is not done within its grace
period plus `STOP_MARGIN` (5 minutes, for the upload) is cancelled and
goes on from the checkpoint it had. A run that finishes during its grace
period reports as usual.

A machine going to sleep stops its checkpointing runs first, with 10
seconds for all of them (`SLEEP_STOP_BUDGET`), before it says goodbye.
Checkpoint tags go when the job ends; the records stay, so the job's page
still shows how often its tasks resumed, until the job itself expires.

### Schedules in a time zone

`ScheduleSpec::tz` (an IANA name, checked against chrono-tz) makes
`Cron::next_in` count in that zone; without it the control plane's local
time as before. `pumasi schedule add --tz`, `tz` in cluster.toml and the
Schedules page set it; the schedule list shows it after the cron line
(`0 9 * * * (Asia/Seoul)`).

### Compatibility

Protocol 14, minor 5 (`CHECKPOINT_MINOR`): checkpointing runs go only to
agents that announced minor 5, and `Stop` only to them; 1.8 agents keep
working and never get such runs. The 1.9 fields of `JobSubmission`,
`ScheduleSpec` and `ApplySpec` are `#[serde(skip)]`, so their postcard
layout (and layout 7 of the stored state) is unchanged; they travel in
new admin ops (`SubmitPlaced`, `CheckJobPlaced`, `SetScheduleExt`,
`ApplyExt`), which a client sends only when one is set and the control
plane joins back into the old ones (`AdminOp::joined`). So a 1.9 CLI
works against a 1.8 control plane for everything that does not use the
new fields, and a 1.8 CLI against a 1.9 control plane (its `apply`
gives the accounts it lists no CPU or memory quota, as a 1.9 cluster.toml
that lists them without one does). New admin ops
and responses (`Resources`, `SetResources`, `Placement`) are appended.

## Phase 26: GPUs (1.10)

Release 1.10 makes the job's timeout stop WebGPU shaders, times WebGPU
adapters with the GPU challenge, measures GPUs without CUDA, lets Docker
tasks share a GPU and lists NVIDIA MIG slices as GPUs. The agent side
lives in `agent/src/webgpu/` (`worker.rs`, `host.rs`, `hash.rs`) and
`agent/src/gpu/nvml.rs`; the cluster side in `cluster/src/gpu.rs`.

### The WebGPU worker process

A wasm task's GPU calls no longer touch wgpu in the agent: the host
functions (`host.rs`) send requests to a worker, `pumasi __webgpu-worker`
(the same binary, started at the task's first GPU call), over its stdin
and stdout as length-prefixed postcard frames (`worker.rs`: `Open`,
`Shader`, `Buffer`, `Write`, `Read`, `Dispatch`, `Wait`, `Release`).
The worker finds the task's adapter by backend, vendor, device id and
name, opens the device with the adapter's limits and the optional
features it has, and runs the same session code as before; it writes a
hello line first, so anything a driver prints before it is skipped. The
agent waits for each answer with the task's deadline and cancellation in
view; when either comes, it kills the worker (taking the device and any
shader still running with it), and the call fails as a timeout or
cancellation, with "the GPU work was stopped at the task's end" in the
task's GPU summary. The task always ends then; whether the GPU drops the
running shader at once is the driver's business (a software rasterizer
stops with the process; Apple's paravirtual GPU in macOS VMs keeps it
running on the host until the host's watchdog, which CI showed).
Dispatches are bounded pieces of work: at most 16
wait on the queue at once (`MAX_IN_FLIGHT`), so a stop never waits behind
a long backlog. Windows starts the worker without a console window. A
worker that dies fails the task's later GPU calls with the tail of its
stderr. Library users that want everything in one process can keep
`Worker::Thread`, which serves the same frames from a thread and cannot
stop a runaway shader; tests use the test binary itself as the worker
(`Worker::test_binary`).

### The GPU challenge over WebGPU

`hash.rs` implements the challenge's hash (`pumasi_proto::gpu::gpu_hash`,
32-bit operations only) in WGSL: each invocation hashes 256 consecutive
values, 64 invocations a workgroup, and a dispatch is sized to take about
100 ms; solutions go to an atomic counter and an array. The agent checks
every answer against the CPU hash before sending it, and measures each
adapter's hash rate at startup. Adapters' rates and features travel in
`FromAgent::WebGpuExtra(SignedWebGpuExtra)` (minor 6, signed like the
WebGPU profile, sent after it), stored in `member_webgpu_extra` with the
cluster's checks of them (`WebGpuExtraRecord`).

The control plane wants an untrusted node's adapters that are not listed
GPUs and have a claim it has not timed, and sends them the usual
`GpuChallenge` with the adapter's slot as the device (only to agents of
minor 6); the agent answers it over WebGPU. Timing, strikes and re-checks
after runs are those of CUDA GPUs; the adapter is then billed at no more
than 1.25 times what was timed (`timed_cap`), and nothing after a wrong
answer.

GPUs the CUDA benchmark cannot measure (AMD, Intel, Apple, NVIDIA without
CUDA) are measured over WebGPU when the agent benchmarks its GPUs
(`needs_webgpu_measure`): the WebGPU FP32 benchmark, buffer-copy
bandwidth and the hash rate fill the device profile's fields, and the
agent answers challenges for those GPUs over WebGPU (`webgpu_checked`),
so the cluster times an AMD GPU like a CUDA one.

### WebGPU features

`WebGpuFeature` names `shader-f16` and `subgroups`. A wasm job's
`gpu = { features = [...] }` travels in `GpuExt` (with the GPU share,
below) and `pick_webgpu_with` keeps to adapters whose extras list every
feature. The adapter JSON a module reads adds `features`, `memory_limit`
and the device's limits.

### Parts of GPUs

`gpus = 0.5` sets `GpuExt::share` in hundredths (`GPU_SHARE_WHOLE` is
100) on a one-GPU request; it is valid for Docker and image jobs (which
then run on Docker). The node's `GpuRuntime` keeps each run's GPUs and,
for a part, its share; `GpuUse` sums them per GPU. `pick_shared` places a
part on the fullest GPU it still fits on (best fit, so whole GPUs stay
free), only on GPUs Docker can use and only when the node's label
`gpu.share` is not `off`; a whole-GPU run takes only GPUs no part is on.
Gang planning and preemption count parts the same way (`Room` holds
`(gpu, share)` pairs). The assignment adds `PUMASI_GPU_FRACTION`,
`TF_FORCE_GPU_ALLOW_GROWTH=true` and `XLA_PYTHON_CLIENT_MEM_FRACTION`
to the task's environment unless it sets them (since 1.16 the cluster's
`PUMASI_GPU_FRACTION` always wins, and MPS limits the part's memory where
it runs; see [phase 32](#phase-32-gpus-116)). The run is billed for its
share of the GPU's billed FP32 and memory, and the receipt's GPU name says
`(0.5 GPU)`. The GPU view's note says how many runs share it and how much
is in use.

### MIG slices

When NVML reports a GPU in MIG mode, `nvml.rs` lists its slices instead
(`nvmlDeviceGetMigDeviceHandleByIndex`, `nvmlDeviceGetAttributes_v2`):
one `GpuInfo` each, with the slice's UUID (`MIG-...`, which Docker's
`--gpus device=` takes), memory, and an FP32 figure scaled from its share
of the GPU's SMs. Slices are not passed through to microVMs. Since 1.16
they are benchmarked and challenged in a child process each (see
[phase 32](#phase-32-gpus-116)).

### Compatibility

Protocol 14, minor 6 (`GPU_MINOR`): `WebGpuExtra` is sent only to a
control plane of minor 6, and adapter challenges only to agents of minor
6; jobs that need features find adapters only on such agents. Parts of
GPUs need nothing new from the agent. `JobSubmission::gpu_ext` is
`#[serde(skip)]` and travels in new admin ops (`SubmitExt`,
`CheckJobExt`) that a client sends only when it is set; schedules refused
it until 1.21 (`ScheduleMore`, [phase 37](#phase-37-cluster-management-121)).

## Phase 27: Windows (1.11)

Release 1.11 runs Docker on Windows machines nobody signs into, without
Docker Desktop, and microVMs on Windows on Arm. The code is
`agent/src/wsl_docker/` (`mod.rs` the parts every platform builds and
tests, `windows.rs` the Windows calls, `tls.rs` the certificates) and
`agent/src/microvm/{vmm,setup}.rs`.

### Docker in a WSL distro Pumasi manages

Docker Desktop starts with a signed-in user, so a Windows provider nobody
is logged into had no Docker. WSL 2 runs Linux without Docker Desktop,
but not as LocalSystem, the agent service's account (`wsl.exe` refuses
it, and distros belong to one user). `pumasi docker setup` (an
administrator terminal) therefore makes:

- a local account, `pumasi-wsl`: a standard user whose password is random,
  never expires and is kept only by Task Scheduler (setup forgets it; a
  new run sets a new one), hidden from the sign-in screen
  (`SpecialAccounts\UserList`), with "Log on as a batch job"
  (`SeBatchLogonRight`, which a task that logs on with a stored password
  needs; `remove` takes it back before deleting the account);
- `%ProgramData%\Pumasi\wsl-docker`, with the `Pumasi` parent owned by
  Administrators so no user who created it first can swap what is inside.
  SYSTEM and Administrators have full control; `pumasi-wsl` may read, and
  change only `distro\` (the distro's `ext4.vhdx`) and `logs\`;
  `tls\client\` (the agent's key) is SYSTEM's and the Administrators'
  alone. Downloads are pinned with SHA-256 like `pumasi vm setup`'s:
  Ubuntu Base 24.04.5 (30 MB, amd64 or arm64) and Docker's static Windows
  CLI (there is no Arm build; Windows on Arm runs it emulated). `bin\`
  holds that CLI and a copy of `pumasi.exe` (the account may not read the
  one in an administrator's profile);
- a CA, a server certificate for `127.0.0.1`/`localhost` and a client
  certificate (ECDSA P-256, rcgen), made once (`--new-certificates` makes
  new ones);
- a scheduled task, `\Pumasi\WSL Docker`: a boot trigger, password logon as
  `pumasi-wsl` (so no one needs to be signed in), no time limit, no
  battery or idle conditions, one instance. It runs `pumasi
  __wsl-docker-run --dir DIR`.

`__wsl-docker-run`, as `pumasi-wsl`, writes the account's `.wslconfig`
(loopback forwarding on, WSLg off), imports `pumasi-docker` from the
Ubuntu Base tarball when `wsl --list` lacks it, and compares a marker in
the distro (`/etc/pumasi/provisioned`: the setup version, a hash of the
server certificate, and whether WSL lends the distro the Windows NVIDIA
driver's `libcuda.so.1`) with what it should be. When they differ it pipes
a script to `sh -s` as root: `apt-get install docker.io iptables ...`,
with a GPU the NVIDIA Container Toolkit from NVIDIA's apt repository and
`nvidia-ctk runtime configure --runtime=docker`, the TLS files,
`/etc/wsl.conf` (no automount of Windows drives, no interop, no systemd)
and the start script; the marker is written last, so a failed run is
tried again, and the distro is terminated so `wsl.conf` applies. Then it
runs the start script, which picks the iptables backend the kernel
supports, mounts cgroup2 if WSL has not, and `exec`s `dockerd
--host=unix:///var/run/docker.sock --host=tcp://127.0.0.1:2376
--tlsverify ...`. The `wsl.exe` it waits on sits in a Job Object, so ending
the task ends the distro. When dockerd ends it starts it again after a
pause (5 s, doubling to 2 minutes, reset after 10 minutes of running);
everything goes to `logs\wsl-docker.log` (cut at 8 MiB).

WSL forwards loopback listeners of the VM to the Windows loopback, so
`tcp://127.0.0.1:2376` reaches dockerd from SYSTEM's agent; any local user
could connect too, and the TLS client check is what keeps them out
(`tls: certificate required`). A container that broke out to the distro's
root would find no Windows drive and no way to start Windows programs.

The agent: `DockerExecutor::detect("docker")` on Windows uses
`bin\docker.exe` when the setup is there (`wsl_docker::installed()`), and
every Docker CLI the agent and `pumasi gpu check` start goes through
`wsl_docker::docker_command`, which adds `DOCKER_HOST`,
`DOCKER_TLS_VERIFY` and `DOCKER_CERT_PATH` for that CLI. A named
`--docker-bin` (Docker Desktop's CLI, Podman) is run as before. When the
daemon does not answer, the agent runs `schtasks /Run` on the task (at
most every two minutes; Task Scheduler ignores it while the task runs),
and the background Docker check picks it up once it answers. GPU Docker
jobs work as with Docker Desktop: `--gpus device=UUID`, and graphics
tasks get `/usr/lib/wsl` read-only, which exists in every WSL 2 distro.

Without WSL, setup still makes everything above, then runs `wsl --install
--no-distribution` and asks for a restart; the boot trigger then sets the
distro up with nobody signed in. `pumasi docker remove` ends and deletes
the task, removes the account's profile (which holds the distro's
registration), the account and the directory, waiting for the VM to let
go of the disk.

CI (`wsl-docker`): setup on a hosted Windows runner checks the account,
the task, the downloads and the client key's ACL, starts the task, and
needs the task's log line written as `pumasi-wsl`. Where WSL 2 starts a
distro (it needs nested virtualization), the cluster's Docker end-to-end
test then runs an agent's Docker jobs on it; elsewhere a notice says how
far it went. The provisioning script and the start script were also run
in an Ubuntu Base chroot on Linux: Docker installed, dockerd answered the
CLI with the client certificate, and refused it without one.

### MicroVMs on Windows on Arm

`pumasi vm setup` on Windows aarch64 installs QEMU 11.1's native Arm
build (`qemu-arm-setup-20260811.exe`, from the same builder as the x64
one). QEMU 11 has WHPX on Arm, with Hyper-V's GICv3 as the only interrupt
controller, so the machine is `virt,gic-version=3` and the accelerator
plain `whpx` (no `kernel-irqchip=off`, which is the x86 workaround), then
`tcg`. The CPU stays `max`, which is the host CPU under WHPX and still
works when QEMU falls back. The Arm guest kernels have no PL011 driver
for `virt`'s UART, so Arm QEMU VMs (on Linux too, where the console was
silent) get a virtio console (`virtio-serial-device` + `virtconsole`,
`console=hvc0`) into the same `serial.log` the agent watches on Windows.
The probe VM that already guarded x86 WHPX runs on Arm too, and now also
fails when QEMU printed `falling back to tcg` (Windows before 24H2 has a
pre-release Arm hypervisor API QEMU does not use), so the agent reports
TCG instead of calling it accelerated. CI builds the Arm binary on x64
Windows, as releases are built, and runs a microVM on a `windows-11-arm`
runner (guest init from a new `ubuntu-24.04-arm` job).

### HCS, measured and not adopted

The research doc left Hyper-V's compute service as a faster but larger
backend. Adopting it means more than an API: HCS boots a Linux kernel
directly (`LinuxKernelDirect`), but its devices are VMBus ones, so the
guest needs a second kernel with Hyper-V drivers (`hv_vmbus`,
`hv_storvsc`, `hv_netvsc`, `hv_sock`) and its disks VHD(X) instead of the
raw ext4 images every other backend shares, and the guest init a VMBus
console and network path. The rule from the roadmap is to adopt it only
if it is clearly faster. CI cannot measure that: on hosted runners WHPX
is nested and the probe VM sends QEMU to TCG. `scripts/windows/boot-times.ps1`
measures it on a real PC: the median of five cold WSL 2 starts (an HCS VM
booting Linux, which is what an HCS backend would cost at least) against
five `pumasi vm run busybox -- true` with WHPX (disks, boot, run, exit).
HCS is worth a backend only if its number is well under half of QEMU's;
until a run on the home cluster's PCs shows that, QEMU with WHPX stays
the Windows backend.

### Code signing

The signing workflow is unchanged (`docs/signing.md`); Windows binaries
are signed once SignPath Foundation approves the project.

### Compatibility

No protocol, store or job-file change. `pumasi docker` is new; agents
on machines without the setup, and every other platform, behave as in
1.10. Linux Arm QEMU VMs change their console from `ttyAMA0` (which the
pinned kernels never had) to `hvc0`.

## Phase 28: operations (1.12)

Release 1.12 closes the operational gaps phase 17 left: limits that hold
across dashboards, an audit log that can shrink, provisioning from the
identity provider, the CLI behind a company proxy, and followers that
answer reads. The code is `proto/src/{limit,scim,net}.rs`,
`cluster/src/{limits,scim}.rs`, the audit and HA modules, and
`dashboard/src/{limit,scim}.rs`.

### Limits

The control plane now limits unauthenticated sign-in calls per peer
(`cluster/src/limits.rs`): 10 at once and then 10 a minute for each
iroh endpoint (`SsoStart`, `SsoFinish`, `SsoDeviceStart`, `LdapLogin`), 5 and then 20
a minute for device-flow polls, and 120 a minute for all peers together,
so a flood from many endpoints cannot keep the leader busy either.
`SsoInfo` is free; callers holding the admin secret (a dashboard) are
exempt, because the dashboard limits per client address itself. A wrong
SCIM token costs the peer the same way, except through such a dashboard,
which counts it as a failure of its client's address instead (charging
the dashboard would let anyone shut the identity provider out).

Dashboards share their limits through the leader with one admin call,
`Limit(LimitOp)`:

- `Take { bucket, key, want }` takes tokens from a shared token bucket
  (`Ticket` keyed by a BLAKE3 hash of the ticket, `SignIn` keyed by
  client address) and returns how many it got and how long to wait.
  The dashboard takes 8 at a time and spends them locally (a lease), so
  a busy ticket costs one round trip per 8 requests, not one each.
- `Failed { ip }` records a failed sign-in or wrong ticket; ten in a
  minute block the address for five minutes everywhere. The reply, and
  `Blocked` every 3 seconds, carry the blocked list, which each
  dashboard checks beside its own.

Only the admin may call `Limit` (it is outside the viewer and submitter
lists), so a dashboard run with another ticket gets "cannot share request
limits" once and keeps its own buckets for good; a dashboard whose
control plane does not answer falls back to its own buckets for a
minute. The numbers are the same as before (`proto/src/limit.rs`, where
`Buckets` and `Failures` moved). They live in the leader's memory: a
failover or restart resets them, which costs an attacker nothing they
did not have before 1.12.

### Audit log pruning

`AuditPrune { through, hash }` checks the whole chain from the current
start, signs an `AuditCheckpoint` with the cluster key (the domain
`pumasi/audit-checkpoint/v1`, the last pruned entry's number, hash and
time, the previous checkpoint's number and the signing time), and writes
it to `meta` in the same Raft batch that deletes the first 50,000
entries; further batches delete the rest. A crash in between leaves a
checkpoint whose entries are partly still there, which is harmless:
reads and `verify` start after the checkpoint. The caller passes the
hash it saw for `through`, so a prune never removes entries the admin
did not save. The prune itself is then logged (`audit.prune`) with the
range and the hash.

`AuditVerify` starts from the checkpoint: it verifies the checkpoint's
signature with the cluster key, then the chain from its hash, and
reports how many entries it checked. `verify_pruned_head` lets
`pumasi audit verify --against HEAD --pruned FILE` check a head saved
before the prune: the saved entries must chain from the old head to the
checkpoint's hash. `--keep-audit` prunes hourly on the leader without
saving, and never the newest entry. `AuditFrom { from, limit }` pages
from a number (the old `Audit { after: 0 }` means "the newest"), which
the prune command needs to read the oldest entries.

### SCIM

`pumasi ui` forwards `/scim/v2/*` to the control plane as
`Scim(ScimRequest)` with the bearer token, method, path, query, body and
its public URL; `cluster/src/scim.rs` does the rest, so every dashboard
and every replica (after a failover) sees the same people. Tokens
(`pumasi-scim-` plus 32 base32 characters) are stored as BLAKE3 hashes
with a label; users and groups live in two new tables and are
replicated like every other write.

It implements what Entra ID and Okta send: `GET` with `eq` filters
joined by `and`, paging, `POST`, `PUT`, `PATCH` (case-insensitive ops,
Entra's `"False"` strings, Okta's path-less values, `emails[type eq
"work"].value`, `members[value eq "id"]`) and `DELETE`, plus the
discovery documents. Unknown attributes are ignored. Until 1.28 SCIM
never granted access, only took it away (1.28 counts its groups at
sign-in and makes personal accounts, see phase 44):

- a user set inactive or deleted has every access ticket named after
  them revoked (`sso:` plus the lower-case `userName` or any e-mail,
  `ldap:` plus the `userName`) and every dashboard session whose parent
  is one of those tickets ended; while inactive, `sso_session` refuses
  them (audited);
- a member leaving a group that a `group:` rule names (by display name,
  id or external id), or a group deleted, ends the member's sessions so
  the next sign-in applies the rules afresh.

Keycloak has no SCIM client, so CI sends Entra- and Okta-shaped request
sequences (unit and state tests) and `scripts/sso-e2e.sh` plays the
directory with curl against a Keycloak-signed-in user.

### The CLI behind an HTTPS proxy

`proto/src/net.rs` reads `PUMASI_PROXY`, then `HTTPS_PROXY`,
`HTTP_PROXY` and `ALL_PROXY` (and their lower-case forms), and hands
iroh's endpoint builder the proxy URL (`http` or `https`, with basic
auth) and a TLS configuration with the built-in roots plus
`PUMASI_CA_FILE` and, when a proxy is set, the system's roots. iroh then
opens relay connections with CONNECT through it; direct paths still try
UDP and fail quietly, so the connection stays on the relay. It applies
to every `--net public` endpoint, so agents and control planes behind a
proxy work too; `PUMASI_PROXY=off` opts a process out. CI
(`cluster/tests/proxy.rs`) runs an iroh relay with a certificate from a
test CA and a CONNECT proxy that records its targets: the CLI reaches
the cluster only through the proxy, and fails without the CA.

### Followers answer reads

Every 2 seconds a leader with followers builds a `ReadCache` (the
status as the owner sees it, the newest 500 events, current node
metrics) and sends it to each follower over the Raft ALPN
(`RaftReq::Reads`); a follower keeps it only from the leader it knows.
`AdminOp::FollowerRead(op)` asks a follower to answer `Status`, `Events`
or `Metrics` (no history) from a copy younger than 6 seconds; it checks
the caller against its replicated store (the admin secret, a live
admin or viewer access ticket, or a dashboard session within its idle
time) and otherwise says `NotLeader`, as for any other call. Submitters,
who see only their own jobs, always go to the leader. `AdminClient::read`
keeps one connection to a follower and falls back to the leader (for 30
seconds after a miss); the dashboard's pages use it, while the API and
the CLI keep reading from the leader.

### Compatibility

New admin calls, responses and the `Reads` Raft message are appended to
their enums. A 1.12 CLI against a 1.11 control plane gets an error for
prune and the SCIM commands, and `audit verify` works as before (no
checkpoint); a 1.12 dashboard against 1.11 keeps its own limits. Upgrade
every replica together: a 1.11 follower cannot decode `Reads` and
drops that connection, which costs only the copy. The two
new tables are created on first start; going back to 1.11 leaves them
unused. Processes that see `HTTPS_PROXY` now use it for relays: set
`PUMASI_PROXY=off` where that is not wanted.

## Phase 29: upgrades that reach the control plane (1.13)

Release 1.13 takes the last machine out of an upgrade by hand: the
control plane installs the rollout's binary itself, restarts into it at
the right moment, and rolls it back when it does not come back healthy.
It also fixes the causes of three CI flakes. The code is
`cluster/src/own.rs` (the records), `cluster/src/server/own_rollout.rs`
(whose turn it is), `cli/src/own_upgrade.rs` (keeping, swapping and
rolling back binaries) and the follow loop in `cli/src/follow.rs`.

### Who installs, and when it restarts

Since 1.3 a control plane follows its binary: when a newer pumasi appears
at the path it started from (an agent on the same machine upgraded the
shared binary), it restarts into it. Since 1.3.1 a leader with no member
agent on its machine installs the rollout's binary for its platform
itself. 1.13 keeps both and changes when the restart happens and what
surrounds it:

- `Cluster::own_upgrade` answers on followers too, from the replicated
  rollout record and the release files the leader copies to its
  replicas (phase 24), and only on a follower that is caught up. A
  release this machine rolled back from (`upgrade/failed.json`) is never
  offered again.
- `Cluster::may_restart(version)` decides the moment. A single control
  plane restarts once the agents' rollout has settled (no download, no
  agent waiting, draining or upgrading). A follower asks the leader for
  its turn (`RaftReq::Turn`): the leader grants one turn at a time, only
  once the agents have settled, and only while every other voter has
  answered in the last 3 seconds, so that the quorum survives the
  restart. The turn ends when the replica reports the new version or
  after 10 minutes. The leader asks every replica's version every 5
  seconds (`RaftReq::Version`, which also carries the last release it
  rolled back from) and restarts last, once every other replica runs the
  new version: openraft 0.9 has no leadership transfer, so the leader
  steps down by restarting, and the others' election timeout picks a new
  leader within a couple of seconds. A leader that comes back before
  that can win again, already on the new version.
- `AdminOp::ControlPlanes` returns the leader's view of every replica:
  version, platform and `ControlPlaneUpgrade` (current, waiting with the
  reason, upgrading, rolled back, no binary for its platform, unknown).
  `upgrade status`, `upgrade latest` and `upgrade rollout --wait` print
  it, and `upgrade latest` fetches binaries for the replicas' platforms
  too.

### The trial

The records live in `<cluster dir>/upgrade/`, next to the agent's own
(phase 4), and work the same way:

1. Before it restarts, the control plane makes sure `previous` holds the
   running binary. The file at its path may already be the new one (an
   agent replaced it), so it looks for a copy with the running image's
   SHA-256: `/proc/self/exe` on Linux, the path itself, the agent's
   `.old` file, the agent's own `previous`. Then it writes `pending.json`
   (the old and new SHA-256 and versions). Without a copy it restarts
   without a rollback and says so.
2. The new binary sees `pending.json` with its own hash and counts the
   start. It commits (deletes the file) once it has been healthy for 10
   seconds: a single control plane or a leader that serves, or a follower
   that follows a leader and has applied its log.
3. A start that fails before the control plane runs, a fourth start
   without a commit (a crash loop under systemd, launchd or the Windows
   service manager, which restart it), or no health within 5 minutes
   (`PUMASI_CP_TRIAL_SECS`) puts `previous` back with the agent's
   replacement code, records the release in `failed.json` and restarts
   (in place on Unix, through the service manager's restart on Windows).

A control plane that rolled back does not restart into that binary again
even if an agent on its machine installs it (`Own::failed_before`).

### Dashboards

A dashboard follows its binary like the control plane, and since 1.13
also follows it down, so it goes back with a control plane that rolled
back. A dashboard on a machine with neither a control plane nor an agent
installs the rollout's binary itself: it reads the rollout
(`RolloutStatus`), checks the release's signature against the cluster key
in its admin ticket, downloads the file with `AdminOp::ReleaseChunk`
(only binaries of the current rollout, 4 MiB at a time), checks the
signed size and SHA-256, and replaces its binary; following it then
restarts the dashboard.

### The flaky checks

- **HA restart.** `RaftLogStorage::get_log_state` read the purge point
  as `LogId` while it was written as `Option<LogId>`: postcard read the
  option's tag as part of the term, so after a purge a restarted replica
  asked for an entry at index 31975955732986110 and refused to start. A
  unit test writes and reads the purge point across a reopen.
- **A failed start** (that one, or any other) left the file store's and
  Raft's databases open in the process, so retries failed with "Database
  already open". `Cluster::start_on` now shuts down what it started when
  a later step fails.
- **The agent cache's garbage collection** removed blobs of a download
  in progress (iroh-blobs protects only tagged data and what changed
  since the last mark), so tasks failed with an I/O error on macOS. A
  download now holds a temporary tag on its hash sequence until it ends;
  a test runs the collector during a partial download.
- **Heartbeats.** The control plane's tick ran every 500 ms with
  `MissedTickBehavior::Burst`, and a control plane that stalled (a
  loaded Windows runner) then judged nodes by a clock that had moved on
  without it. The tick now notices how late it is and moves every online
  node's last-seen time forward by the stall, so only silence while the
  control plane was listening counts.
- **The Intel Mac service check** (a control plane service answering
  only after a minute or more, and once not at all after a restart) is
  not explained yet; `scripts/ci/service-cluster.sh` records how long
  each wait took and, on a timeout, what the client said, the sockets
  and the processes.

CI checks the whole path with real binaries as services on Linux, macOS
and Windows (`scripts/ci/service-own-upgrade.sh`): the latest published
release upgrading to a build of the commit, and a build of the commit
upgrading to one that dies at start (a test hook,
`upgrade/test-exit-at-start`), rolling back after the fourth start,
then upgrading for real; a lone dashboard installs the binary itself.
`replicas_upgrade_one_at_a_time` in `cluster/tests/ha.rs` rolls three
replicas with a job running across the leader's restart. The Long
checks workflow soaks on Windows and repeats each once-flaky test 50
times on its runner.

### Compatibility

`AdminOp::ControlPlanes` and `ReleaseChunk`, their responses, and
`RaftReq::Version` and `Turn` are appended to their enums; the agent
protocol and the storage layout do not change. A 1.12 replica cannot
answer `Version` or grant a `Turn`, so the 1.13 leader waits for it
("older than 1.13: upgrade it by hand") and a 1.13 follower waits for a
1.12 leader: replicas go to 1.13 by hand once. A single 1.12 control
plane installs 1.13 and restarts into it as before, without a trial.

## Phase 30: old Intel Macs (1.14)

Release 1.14 is for the 2014 iMac that takes image jobs only as microVMs:
the second task of an image no longer pays for a boot, a microVM task can
checkpoint like a Docker task, and Macs report their CPU and GPU
temperatures and GPU power. The code is `agent/src/microvm/pool.rs` (the
warm pool), the pool and stop paths in `agent/src/microvm/mod.rs`, the
guest's `pool` mode in `guest/src/init.rs`, the shared disk formats in
`guest/src/lib.rs` and `proto/src/vmdisk.rs`, and `agent/src/sensors.rs`.

### The control disk

The guest only talks to the host through virtio disks, and the backends
(Firecracker, QEMU, Virtualization.framework) share no other channel that
works everywhere. A warm guest therefore gets a fourth disk, the control
disk, which starts with `PUMASI-CONTROL01` and the idle limit, and has a
stop block at 4 KiB, a task header at 8 KiB (`PUMASI-TASK-0001`, the
length and the SHA-256 of the input) and the input tar from 1 MiB. The
guest reads it with `O_DIRECT`, so it sees what the host wrote rather
than its own page cache. The host writes the input first, syncs, and
writes the header last, so a guest never acts on half a task, and the
guest checks the hash before it starts.

### Warm guests

A guest booted with `pumasi.mode=pool` mounts its image and scratch disk,
prints `pumasi-guest: ready` on its console and polls the task header
every 25 ms. When a task arrives it prints `pumasi-guest: task received`
and continues exactly like a cold guest: unpack the input, run, write the
output disk, power off. A guest runs one task and is never reused, so
nothing is shared between tasks; one that gets no task within its idle
limit powers itself off.

`WarmPool` keeps them, keyed by image digest, vCPUs and memory: at most
one spare per key, `--warm-vms` (2 by default, `0` turns it off) in all,
within a quarter of the machine's memory, none while the machine runs on
battery (`SystemProbe::on_battery`, checked by a tidier every 20 seconds
along with the idle limit of 10 minutes). Booting one for another image
evicts guests of other images that have waited more than 30 seconds.
After a microVM task starts, the agent boots a spare for the same key in
the background, so the next task of the image (with the same size) takes
it. Its disks are sparse files sized for the largest task the pool takes
(16 GiB of input, the store's output limit), so any eligible task fits;
tasks with a network card, GPUs or larger inputs boot cold as before.

The handover checks each step: a guest that has not printed `ready`
within 90 seconds is dropped, and one that does not print `task received`
within 15 seconds of its task is killed, the task boots cold, and the pool
turns itself off on that node with a warning. That is the fallback for a
backend whose writes to an open disk the guest does not see (QEMU and
Firecracker are checked in CI; Virtualization.framework and WHPX are
not). Each warm guest's VMM pid is written next to its disks, and an
agent that starts again kills the VMMs a previous run left
(`pool::kill_stale`, matching the process's command line to the
directory).

### MicroVM checkpoints

A checkpointing task's previous checkpoint goes into the input tar under
`checkpoint/`, and the guest unpacks it into `/checkpoint` (writable by
the task's user). When the run has to move, the agent writes a stop
request to the control disk (every checkpointing microVM gets one, warm
or not): `TERM` sends SIGTERM to every process in the guest and the
agent waits the job's grace period; `KILL` follows if the task is still
running, and the VM is killed 60 seconds after that. The guest's output
tar carries `/checkpoint` back as `checkpoint/` entries (at most 100,000
files and the job's checkpoint limit), and the agent unpacks them into
the same directory a Docker task's checkpoint uses, so the control plane
stores and hands it on exactly as in phase 25. A stop the task ignores,
or one that kills the VM before it wrote its output, fails the run like
a Docker task that does not save in time.

The control plane sends microVM runs that checkpoint only to agents of
protocol minor 7 (1.14) or later; older agents would run them without
passing the stop on.

### Mac sensors

sysinfo already reads some SMC and HID temperatures as components; 1.14
adds what it leaves out. On Intel Macs the agent opens `AppleSMC` through
IOKit and reads the CPU die and proximity keys (`TC0D`, `TC0P`, ...),
the integrated GPU's (`TCGC`) and a discrete GPU's (`TG0D`, `TG0P`, ...)
temperatures, and the CPU package, integrated GPU and discrete GPU powers
(`PCPC`, `PCPG`, `PG0R`, ...), decoding `sp78`, `fpe2`, `flt ` and the
other SMC types. On Apple Silicon it loads `libIOReport.dylib` at run
time and samples the Energy Model group over the metrics interval for CPU
and GPU energy, and takes the CPU and GPU temperatures from the HID
sensors sysinfo lists, by name. The hottest
reading joins the node's temperature (so the temperature alert fires for
Macs), and GPU temperature and power go to the matching GPU: the
integrated Intel GPU gets the integrated readings, a discrete GPU or an
Apple GPU the other. `pumasi sensors --raw` prints the readings and the
raw keys in the same format as the recorded fixtures, which the parsing
tests use (a 2014 iMac and a 2017 MacBook Pro over SMC, an M1 over
IOReport). CPU package power is read here and, from 1.15, sent beside
each sample (phase 31).

### Intel builds without an Intel runner

Release builds of `x86_64-apple-darwin` already ran on Apple Silicon.
CI's `rosetta` job does the same for every pull request, checks that the
binary's minimum OS is 10.15 and that it does not link
Virtualization.framework, and runs it and the Intel test suites under
Rosetta 2. When GitHub retires `macos-15-intel`, the SMC readings, Intel
GPUs and Virtualization.framework on Intel are left to real Intel Macs.

### Compatibility

`PROTOCOL_MINOR` is 7. `RunSpec.checkpoint_limit` is skipped when zero,
so a 1.13 guest's spec and a 1.14 agent's are the same for tasks that do
not checkpoint, and the control disk only appears in pool mode or for a
checkpointing task. Job files and stored state do not change.

## Phase 31: monitoring and the dashboard (1.15)

Release 1.15 moves what phases 22 and 23 left in the CLI into
`cluster.toml` and the browser, and fills in sensors and the network to
the store. The code is `proto/src/text.rs` (message keys),
`proto/src/manage.rs` (the file's new tables), `cluster/src/monitor.rs`
(keyed events, file silences, pushed samples), `cluster/src/net.rs` and
`proto/src/probe.rs` (the store as a probe target), `agent/src/gpu/hwmon.rs`
and the `kmt` module of `agent/src/gpu/usage.rs` (sensors), the `Streamer`
in `guest/src/init.rs`, and the dashboard's `pages/settings.rs` and
`pages/nodes.rs`.

### New data in new calls

postcard encodes a struct by position and has no optional trailing
fields, so a message an older peer reads cannot grow. Every addition is
therefore a new variant at the end of an enum, which an older peer
refuses as a whole and a newer one can fall back from:

- `AdminOp::ApplyMore { spec, ext, more }` carries an `ApplySpec` with
  `ApplyMore` (the alert tuning, the file's silences, and the schedules
  whose jobs to keep). `AdminOp::apply` sends it only when `more` is not
  empty, so a file without the new tables still reaches a 1.14 control
  plane.
- `AdminOp::MetricsWait`, `EventsKeyed` and `AlertTexts` are reads; a
  dashboard that gets an error from one uses the 1.14 call instead.
- `FromAgent::MetricsExtra` follows each `Metrics` from an agent whose
  control plane speaks minor 8; it carries what the agent reads beyond
  `NodeMetrics` (for now the CPU package power).

### Thresholds and silences in the file

`[alerts]` keeps its policy keys and gains `repeat`, `resolved`, `nodes`
and `labels`; when any of these four is present the file states the whole
`AlertTuning` (left-out keys take the defaults), and `[alerts.nodes.X]`
becomes the selector `name=X`. With none, `apply` does not touch the
tuning, so 1.14 files mean what they meant. `apply` compares the tuning
and prints one line per change (`alerts on name=laptop: ...`).

A `[silences.NAME]` becomes a `FileSilence`. Its id is the first four bytes
of SHA-256 over `pumasi/silence/NAME`, eight hex digits like any silence,
and it is stored with `by = "cluster.toml"`; applying the file again
finds it by that id and changes nothing when rule, nodes, end and comment
match. An end in the past is skipped with a line rather than refused, so
an old file still applies. `--prune` removes stored silences by
`cluster.toml` whose ids the file does not list; the dashboard never
prunes. `until` takes a TOML date-time or date or the same as text; a
time without an offset is local to the machine that runs `apply`.

A schedule without `job` is resolved with a placeholder job and listed
in `keep_jobs`; the control plane swaps in the stored schedule's job (with
the file's `account`, when it gives one) before comparing, so the diff
names only what the file changed, and a missing schedule is skipped.
This is what lets the dashboard's editor, which cannot read job files,
list and change schedules.

### Message keys

`Text { key, args, inner }` names a template in `proto/src/text.rs`,
where each key has an English and a Korean form with `{0}`, `{1}` and
`{inner}` (an alert's resolved and silenced notices wrap the alert's own
text). The control plane builds every event and alert message as a
`Text`, renders the English form into `EventView.message` as before, and
keeps the `Text` in a new table, `event_texts`, keyed by the event's
sequence number and pruned with the events; firing alerts keep theirs in
memory. A test checks that both forms of every key use the same
arguments. The dashboard asks for keyed events and alert texts only on a
Korean page and renders them there; a key it does not know (a newer
control plane) falls back to the English message.

### Pushed samples

The monitor keeps a `watch` counter that goes up with each sample.
`MetricsWait { node, after_unix, wait_secs }` returns at once when the
node's newest sample is newer than `after_unix`, else waits on the
counter until one is or `wait_secs` (at most 30) pass, and answers the
same view as `Metrics` plus each node's `NodeMetricsExtra`. It runs
outside the state lock, in the admin connection's own task. The
dashboard's server-sent event stream for a node's charts loops on it,
passing the time of the last sample it drew, so each event follows a
sample by a round trip; against a 1.14 control plane the first call
fails and the stream polls every 2 seconds. The charts carry
`data-source="push"` or `"poll"` and the sample time, which is what the
Playwright test watches.

### The store as a probe target

The control plane's endpoint now also accepts the probe ALPN with the
same `ProbeServer` the agents run (moved from the agent crate to
`proto/src/probe.rs`). `tick_net` adds `@store`, with the control plane's
own address, to each agent's targets, and the oldest pair goes next as
before; a 1.6 agent probes whatever address it is given, so agents need
no change. The link is stored and shown under the node's name and
`@store`, the matrix's last column.

### Live microVM output

The guest's pump used to copy the task's pipes to the output files and
print each chunk to the console inline, stopping after 1 MiB so that a
slow serial console could hold the task up only that long. Now the pump
only copies, and a second thread (started after the fork, so the child is
forked from a single-threaded init) reads the files by offset behind it,
up to `LIVE_MAX_BYTES`, which is now the result's `MAX_STREAM_BYTES`
(4 MiB). When the task ends the pump stops the thread; the result carries
the whole output, which continues what was already streamed.

Where the thread sends it depends on the backend. Firecracker's and
QEMU's 8250 serial port carries about 15 KB/s, and every byte printed is
time the guest's vCPU spends in the console driver, so 5 MiB of base64
there takes longer than the task's timeout. The agent therefore sets
`RunSpec::live_disk` for those backends and makes the output disk
`LIVE_REGION_BYTES` larger: the last 8 MiB + 4 KiB of the disk hold a
header (`PUMASI-LIVE-0001`, the two lengths, a checksum) and 4 MiB for
each stream. The thread writes each stream's new bytes there with
`O_DIRECT | O_SYNC`, 256 KiB at a time, rewriting a partly filled last
block as it grows, and then the header; so the disk file on the host
holds the data before the header counts it. The result's tar starts at
offset 0 and never reaches the region. The agent's `LiveTail` reads the
header and the new bytes from the disk file every 200 ms, besides the
console. A guest that finds its disk smaller than the spec says (an older
agent) prints `live_frame` lines on the console as before; vz keeps the
console too, since `hvc0` is a virtio console and a disk image under
Virtualization.framework may be cached away from the file. Warm guests'
output disks have the region whichever backend runs them.

### Sensors

On Linux, `Sensors` reads the GPU's own hwmon directory under its PCI
address: the temperature labelled `edge` (amdgpu), `pkg` or `gpu` (Intel),
else `temp1`; power from `power1_average` or `power1_input`, else as the
rate of `energy1_input` (microjoules) between two samples. Intel's
integrated GPU, which has no hwmon of its own, takes the coretemp
`Package id` temperature and the `uncore` RAPL domain. The CPU package
power is the sum of the `package-N` RAPL domains, with the counter's wrap
from `max_energy_range_uj`. Everything reads under a root directory, so
the tests use a fake sysfs. On Windows, `D3DKMTQueryAdapterInfo` with
`KMTQAITYPE_ADAPTERPERFDATA` (WDDM 2.4) gives each adapter's temperature
in tenths of a degree; gdi32 is loaded from System32 at run time, so the
agent still starts on older Windows.

### Compatibility

`PROTOCOL_MINOR` is 8. The state database gains `event_texts` (opened at
start, so a 1.14 database simply has none) and keeps layout 7; rollouts
upgrade followers before the leader, and a 1.14 replica never reads the
table. A 1.14 dashboard against a 1.15 control plane works as before; a
1.15 dashboard against a 1.14 control plane falls back on every new call
and leaves the thresholds and schedules out of its editor.

## Phase 32: GPUs (1.16)

Release 1.16 gives parts of NVIDIA GPUs a memory limit, benchmarks MIG
slices, lets WebGPU tasks draw and use several adapters, and runs WASI
preview 2 components. The code is `agent/src/gpu/mps.rs` (MPS),
`agent/src/gpu/mig.rs` (slices), `agent/src/webgpu/draw.rs` and the new
requests in `webgpu/worker.rs` (drawing), `webgpu/host.rs` (several
adapters, the new imports), the `Program` and `Wasi` enums in
`agent/src/executor.rs` (components), `GpuSharing` in `proto/src/gpu.rs`
and `cluster/src/gpu.rs`.

### MPS

At startup an agent that has Docker and NVIDIA GPUs calls `Mps::start`.
It needs Linux, root, a GPU of compute capability 7.0 or newer that is
neither a MIG slice nor bound to `vfio-pci`, and `nvidia-cuda-mps-control`
(on `PATH`, in `/usr/bin` or `/usr/local/cuda/bin`, or named by
`PUMASI_MPS_CONTROL`). If a daemon
already answers at the default pipe directory (`CUDA_MPS_PIPE_DIRECTORY`,
else `/tmp/nvidia-mps`) the agent uses it; otherwise it starts one with
`-d` and pipe and log directories under its data directory, waits for the
control pipe, checks that `get_server_list` answers, and sends `quit` when
it exits. The result goes to the control plane as
`FromAgent::GpuSharing(GpuSharing { mps, note })` (minor 9): the indices
of the GPUs whose parts get a limit, and why there are none when there
are none ("MPS needs Linux (Windows and WSL have none)", "MPS needs the
agent to run as root", ...).

When a part of one of those GPUs is assigned, the agent reads its share
from `PUMASI_GPU_FRACTION` (which the cluster now always sets itself) and
`MpsPart::docker_args` adds `--ipc=host`, the pipe directory mounted at
`/tmp/nvidia-mps`, `CUDA_MPS_PIPE_DIRECTORY`,
`CUDA_MPS_PINNED_DEVICE_MEM_LIMIT=0=<MiB>M` (the share of the GPU's
memory; the container sees one GPU, so its device is 0) and
`CUDA_MPS_ACTIVE_THREAD_PERCENTAGE` (the share, at least 1). The daemon
serves one user and runs as root here, so an image whose `User` is not
root runs without the limit, with a line in its stderr. Client variables
can only tighten what the daemon allows, and a task could unset them in
its own container, so the limit stops accidents (a framework that takes
all the memory) rather than a hostile task; MIG is the hard boundary.

The GPU view's note says "shared by N runs (X GPU in use, memory limited
by MPS)" or "(..., time-sliced, memory on trust)", and an idle GPU whose
parts would be limited says "parts get a memory limit (MPS)".

### MIG slices

CUDA enumerates at most one MIG slice per process, the one named in
`CUDA_VISIBLE_DEVICES` before CUDA initializes, and the agent has CUDA
open for its whole GPUs. So each slice is measured in a child process:
the agent runs its own binary as `pumasi __cuda-slice measure` (or
`solve`, with the challenge as JSON on stdin) with the slice's UUID in
`CUDA_VISIBLE_DEVICES`; the child opens the one device CUDA shows
(`Gpu::open_visible`), runs the whole-GPU kernels and prints one line. A
child gets 180 seconds. The measured FP32, bandwidth and hash rate
replace the share of the parent's figures, and the slice answers GPU
challenges the same way, so slices are billed and checked like whole
GPUs.

### Drawing

Each new import is one WebGPU call or pass. Descriptors are JSON with
WebGPU's names, parsed into structs that refuse unknown fields
(`TextureDesc`, `SamplerDesc`, `RenderShaderDesc`, `RenderPass`), and
format, filter, topology and blend names go through wgpu's serde names,
so `"rgba8unorm"` and `"src-alpha"` read as in the browser. A texture
keeps its default view; its bytes count against the task's GPU memory
limit like buffers, and `Release` destroys it. `write_texture` and
`read_texture` take tightly packed rows; reading copies through a buffer
with rows padded to 256 bytes and strips the padding. `bind_group` names
a shader (compute or render), a group index and (binding, handle) pairs;
`dispatch_groups` and `render` bind the groups at `@group(0..n)`. A
render pass names its pipeline, colour attachments (texture handles, load
and store ops, clear colour, optional resolve target), an optional
depth-stencil attachment, bind groups, vertex buffers, an index buffer,
viewport, scissor rectangle and a list of draws, and is submitted at once.
Buffers now also have `VERTEX` and `INDEX` usage.

### Several adapters

A wasm job's `gpus` may be 1 to 8 (`MAX_WEBGPU_PER_TASK`);
`pick_webgpu_with` takes that many free adapters of one node, hardware
first, then by FP32. The agent opens one worker session per adapter on
first use; each session tags its handles with its adapter (`tag << 16 |
n`), so a call finds the right worker from the handle and refuses handles
of another adapter. `select(n)` sets the adapter that new objects go to.
Each adapter gets an equal share of the task's GPU memory limit, `wait`
waits on every open adapter, and the summary names them all. The control
plane sends such tasks only to agents of minor 9.

### Components

`is_component` looks at the header's layer field (bytes 6 to 8, `1 0`
for components). A component is compiled as a `Component` and linked
with `wasmtime_wasi::p2::add_to_linker_sync`; the store's WASI context is
a `WasiCtx` and a `ResourceTable` instead of the preview 1 context, built
from the same arguments, environment, preopened directories and pipes.
The run instantiates `wasi:cli/command` and calls `run`; an `Err` is
exit code 1, and a component without that world fails as a task error.
Fuel, the epoch deadline and memory limits apply as to core modules.
Components get no `pumasi_webgpu` imports (Wasmtime does not run
`wasi:webgpu`), so a WebGPU task that sends one fails with that reason.

### Compatibility

`PROTOCOL_MINOR` is 9. `GpuSharing` is sent only to a control plane of
minor 9; a 1.15 control plane sees time-sliced parts. Agents older than
1.16 run parts without limits and get no tasks with several adapters.
The state keeps layout 7.

## Persistence

`state.redb` in the cluster directory holds: `meta` (admin secret, cluster
name, policy, layout version), `members`, `tokens`, `jobs` (metadata),
`tasks` keyed by `(job, index)` so a completion rewrites only that task
(including its output files and check record), `modules` keyed by hash,
which holds both WASM modules and input file bundles, `accounts`, `ledger`
keyed by sequence number, `holds` and `receipts` keyed by run
`(job, index, attempt, check)`, and `carry` keyed by (consumer, provider).

Postcard is not self-describing, so `meta.schema` versions the record
layout, and older layouts are migrated in place on first open. A phase 1
database (no version) becomes layout 2: members become owner machines, jobs
belong to `owner` and are not deterministic. Layout 3 (phase 3) adds
`microvm_cpu_hour` to the stored policy, starting at the Docker price.
`Executor::Microvm` was appended to the enum, so older records decode
unchanged. Phase 4 adds no new record layout: the rollout lives under the
new `meta.rollout` key and uploaded binaries are files in
`<cluster dir>/releases/`. Phase 6 adds none either.

Layout 4 (phase 7) moves the ledger from credits to milli-CU at the price
the cluster charged for a Docker core-hour (`docker_cpu_hour`, 0.05 credits
by default, so one credit becomes 20 CU). Balances and held amounts are
converted with largest-remainder rounding so the total stays exact, open
holds keep their release time, the credit ledger and receipts are kept in
`credit_ledger` and `credit_receipts`, and the old rate is in
`meta.credit_cpu_hour`. The converted ledger starts with one `Convert`
entry per account with a balance, and task costs are converted too. Members gain the profile and the last benchmark check. On the
next start the control plane re-countersigns each credit receipt as a CU
receipt at score 1000 (the node signature still holds because `Usage` is
unchanged) and marks it done in `meta.credit_receipts_converted`.

Phase 8 adds tables without changing a layout (still 4): `job_ext` and
`task_ext` (a job's mounts, output dataset, private image state; a task's
mounts and stored outputs, including check runs), `datasets` keyed by
(name, version), `quotas`, `secrets` and `uploads`, and the meta keys
`storage_policy` and `storage_billed`. Blob data lives in `blobs/`.

Layout 5 (phase 9) adds the two GPU rates to the stored policy (migrated
from the layout 4 policy with the defaults) and the tables
`member_devices` (each member's signed device profile and its GPU checks)
and `job_gpu` (a job's GPU request, kept apart so job metadata keeps its
layout). Receipts with GPU billing use the new receipt layout; older ones
decode with the previous one.

Layout 6 (phase 10) adds tables and changes no record, so the migration
only writes the version: `job_sched` (a job's priority, selector,
tolerations, dependencies and schedule, apart from job metadata like
`job_gpu`), `node_config` (labels, taints, cordon per member),
`account_quotas`, `preempted` keyed by run, `access` and `schedules`.
`JobSubmission` gained fields at the end, which matters for stored
schedules: a later change to it needs a migration of `schedules`.

Phase 11 adds tables and keeps layout 6: `events` keyed by sequence
number, `metrics` keyed by (node, tier, step start), `webhooks` by name,
and the meta key `alert_policy`. An older control plane opening the file
ignores them.

Phase 13 keeps layout 6 and adds the table `raft_sm` (applied log id and
membership) to `state.redb`, and `raft.redb`, `snapshot.bin`,
`endpoint.key` and `join.peers` beside it on replicas.

Phase 15 moves to layout 7: schedules embed a `JobSubmission`, which
gained two fields, so `migrate_v6` re-encodes each stored schedule
(without a queue timeout or GPU capabilities). The tables
`account_policies` (by account) and `job_origin` (by job id) are new;
like every table they come last in the `tables!` list, so Raft batches
from replicas of the same version agree on table numbers.

Phase 16 keeps layout 7. `Tier::Confidential` was appended to the enum,
so stored jobs decode unchanged; the tables `measurements` (by
measurement id) and `trusted_nodes` (by node id) come last. Job keys are
derived, and sealed inputs and leases are not stored.

Phase 17 keeps layout 7 and adds the table `audit` (by sequence number,
last in `tables!`) and the meta key `sso`. Expired jobs are deleted from
`jobs`, `job_ext`, `job_gpu`, `job_sched`, `job_origin`, `tasks`,
`task_ext`, `preempted` and `modules`.

Phase 20 (1.4) keeps layout 7 and adds the table `task_times` (by job
and task index, last in `tables!`): the queue wait and the node's fetch,
pull and upload times of the run that counted. They are deleted with
their job.

Phase 22 (1.6) keeps layout 7 and adds no table: the meta keys
`alert_tuning`, `alert_silences` and `net_links` (postcard records), and
rows of the 10 s tier in `metrics`, which an older control plane loads
and prunes like the other tiers (1.5 already read every tier back, it
only never wrote the first).

Phase 23 (1.7) keeps layout 7 and adds the table `ui_sessions` (by the
hash of a session's secret, last in `tables!`; postcard `SessionRecord`s
holding the hash, never the secret) and the meta key `rollout_canary`.
An older control plane ignores both; its dashboard sessions are in
memory as before.

Phase 25 (1.9) keeps layout 7 and adds the tables `job_place` (a job's
placement, by job id), `checkpoints` (by job and task index: the
checkpoint's root, size, files, node and how often a run resumed from
it), `account_resources` (CPU and memory quotas, by account) and
`schedule_ext` (a schedule's time zone and its job's placement, by
name), last in `tables!`. Expired jobs lose their `job_place` and
`checkpoints` rows. An older control plane ignores them.

Phase 26 (1.10) keeps layout 7 and adds the tables `job_gpu_ext` (a
job's GPU share and WebGPU features, by job id) and
`member_webgpu_extra` (a node's signed WebGPU extras and the cluster's
checks of its adapters, by node id), last in `tables!`. An older control
plane ignores them.

`PROTOCOL_VERSION` is 14 (phase 16, above): protocol 5 (phase 4) added `UpgradeHello` and the
upgrade messages, protocol 6 appends `AgentHello::availability` and
`FromAgent::Availability`, protocol 7 adds `FromAgent::Perf` and
`BenchResult` and `ToAgent::Benchmark` and `Rebenchmark`, which the control
plane sends only to agents of protocol 7 or later. Protocol 8 appends the
mount, output, image and peer fields to `TaskAssignment` (postcard ignores
trailing fields, and only protocol 8 agents get store tasks) and adds
`FromAgent::Report` and `StoreState`. Protocol 9 appends
`TaskAssignment::gpus` and adds `FromAgent::Devices` and `GpuResult` and
`ToAgent::GpuChallenge`; only protocol 9 agents get GPU or microVM network
tasks and challenges. Protocol 10 adds `FromAgent::Metrics` and
`FromAgent::Logs`; since the control plane refuses agents newer than
itself, an agent sends them only to a control plane that knows them. The hello is unchanged. Protocol 11 adds `HelloReply::NotLeader` and
`ToAgent::Replicas`; a protocol 10 agent talking to a follower sees an
unknown reply and retries, so it reaches the cluster only while the replica
it joined leads. Protocol 12 adds `FromAgent::WebGpu`; protocol 11 agents
get no wasm jobs with GPUs. Protocol 13 is described under phase 15.
Protocol 14 (phase 16) appends `TaskAssignment::confidential` and adds
`FromAgent::Tee`, `FromAgent::Attest` and `ToAgent::Keys`; confidential
runs go only to protocol 14 agents. The control plane accepts hellos from
`MIN_AGENT_PROTOCOL` (5) up: `AgentHello::decode` tries the current layout
and falls back to the protocol 5 one (available), so phase 4 and 5 agents
keep working and can take a rollout. Upgrade the control plane first; it
rejects agents newer than itself. Phase 3 agents cannot be upgraded
remotely; install a current binary on them once.

## Phase 33: Windows (1.17)

Release 1.17 makes `pumasi docker remove` finish in one go, lets `pumasi
docker setup` repair a machine someone changed by hand, reads Windows CPU
temperatures from more hardware monitors, and writes the `cluster.toml`
silences back into the dashboard's editor. The code is
`agent/src/wsl_docker/` (`remove`, `stop_vm`, `run_stop`,
`repair_account`, `task_drift`), `agent/src/win_temps.rs` (temperature
sources, HWiNFO's shared memory) and `file_silence_by` /
`Silence::file_name` in `proto/src/monitor.rs`. No protocol or storage
change: the agent protocol stays 14 minor 9 and the stored layout 7.

### `docker remove` in one go

A WSL 2 VM belongs to one user: only `pumasi-wsl` can unregister its
distro or shut its VM down, and while that VM runs Windows keeps the
account's profile (and with it the distro's registration) loaded, which
is why 1.11's `remove` could not delete the profile until a restart. In
1.17 `remove`, after ending the boot task, gives the account a fresh
password (nobody keeps the old one), puts back its flags and its "Log on
as a batch job" right, and registers `\Pumasi\WSL Docker stop`: a task
with no trigger, the same password logon and a ten-minute limit, running
`pumasi __wsl-docker-stop --dir DIR` from the account's copy of the
binary. That program runs `wsl --unregister pumasi-docker` (which deletes
the distro's disk) and `wsl --shutdown`, logs both, and writes what it did
to `logs\stopped`. `remove` waits up to four minutes for that file and for
the task to end, deletes both tasks, ends anything still running as the
account (`taskkill /FI "USERNAME eq pumasi-wsl"`), then removes the
profiles: the account's by SID, and any unloaded `pumasi-wsl` or
`pumasi-wsl.*` profile (left by an account someone deleted and made again
by hand). On GitHub's Windows runners the profile's hive stays loaded
after all that, with no process of the account left and through a restart
of the WSL service ("being used by another process"); Windows lets go of
a batch logon's hive at the next restart. So when the account's own
profile cannot go within about 40 seconds, `remove` registers
`\Pumasi\WSL Docker profile <SID>` (`profile_cleanup_xml`): at boot, as
SYSTEM, it removes the profile with that SID only (an account made again
with the same name has another) and then deletes itself, or tries again
at the next boot. `remove` says so and exits 0 once the directory is gone
and the profile is either removed or scheduled. Without
WSL (nothing to stop) or without the account it skips the stop task.

### `docker setup` repairs

`setup` always set a new password, granted the batch right, hid the
account and registered the task with `/F`; 1.17 adds what that missed and
says what it found:

- the account's flags (`NetUserGetInfo` level 1): disabled or locked out
  is cleared, "password never expires" and "cannot change password" are
  set again (`account_flags::repair`); it is taken out of the
  Administrators group, named by its well-known SID, since the task is
  meant to run as a standard user;
- the registered task (`schtasks /Query /XML`) against the one `setup`
  writes (`task_drift`): disabled, no boot trigger, no stored-password
  logon, another program or arguments, a time limit, or stopping on
  batteries. It is registered again either way;
- inside the distro, the task's start compares `/etc/wsl.conf` and the
  start script with what provisioning writes and provisions again when
  either was edited, like a changed marker does.

A distro whose registration is gone (a profile reset, an account made
again) was already registered again from its disk by 1.11's task.

### Windows temperatures

`win_temps::Sources` lives on the WMI thread (COM objects stay on the
thread that made them) and reads, every 10 seconds:

| Source | Query | Needs |
| --- | --- | --- |
| `acpi` | `MSAcpi_ThermalZoneTemperature` in `root\WMI` (tenths of a kelvin) | administrator |
| `zone` | `Win32_PerfFormattedData_Counters_ThermalZoneInformation` in `root\cimv2` (`HighPrecisionTemperature`, tenths of a kelvin, else `Temperature`) | nothing (1.17) |
| `lhm` | `Sensor` where `SensorType = 'Temperature'` in `root\LibreHardwareMonitor` | it running |
| `ohm` | the same in `root\OpenHardwareMonitor` | it running (1.17) |
| `hwinfo` | the file mapping `Global\HWiNFO_SENS_SM2` | HWiNFO with "Shared Memory Support" (1.17) |

The monitors' namespaces are looked for again every 30 reads, since they
may start after the agent. HWiNFO's mapping is opened, copied (its size
from `VirtualQuery`) and closed on each read; `hwinfo::parse` checks the
`HWiS` signature (`DEAD` once HWiNFO stops sharing), bounds the element
counts and sizes from the header, steps by the header's element sizes
(HWiNFO 7 appends UTF-8 names to each element), keeps the readings of type
1 (temperature), names them `sensor: label` with the owner's names where
given, and converts °F. Readings whose names say they are a distance to
TjMax or a limit are dropped (`is_temperature`): LibreHardwareMonitor and
HWiNFO both list "Distance to TjMax" as a temperature, which 1.16 counted
and which could beat a cool CPU's real temperature. The hottest plausible
reading (1 to 150 °C) is the node's temperature. `pumasi sensors --raw`
on Windows prints every reading with its source.

### Silences in the editor

1.15 stored a `cluster.toml` silence with `by = "cluster.toml"`, so the
editor, which writes the cluster back as a file, could not name it. A
`Silence` is a postcard record in the state database and in the admin
protocol, where a new field would change both formats, so 1.17 puts the
name in `by` instead: `cluster.toml/NAME` (`file_silence_by`).
`Silence::file_name` believes the name only when `file_silence_id(name)`
gives the silence's id; `from_file` accepts both forms, so `apply
--prune` still finds 1.15's silences, and `FileSilence::same_as` wants the
new form, so applying a file once more rewrites them with their names
("updated"). The editor writes `[silences.NAME]` with `rule`, `nodes`,
`until` (RFC 3339, UTC) and `comment`, which reads back as the same
silence, so Preview right after loading says "Nothing to change".

### HCS and signing

Neither moved: no `scripts/windows/boot-times.ps1` numbers have come from
real PCs yet, and SignPath Foundation has not approved the project, so
`release.yml`'s `sign` job is still skipped. Both stay as they were in
1.11: QEMU with WHPX is the Windows microVM backend, and binaries are
unsigned (README "Smart App Control").

## Phase 34: File store and microVM networks (1.18)

Release 1.18 widens the microVM network (UDP, IPv6, per-job allow lists
and bandwidth caps, egress on the receipt), gives Firecracker a network
through TAP devices, takes private images from the file store after the
first pull, and lets node labels set a node's cache size and each
account's share of it. The agent protocol stays 14 and goes to minor 10
(`NET_MINOR`); the stored layout stays 7 with one new table, `job_net`.

### Allow lists and caps

A job file's `network` is `true`, a list of rules or a table
(`{ allow = [...], mbps = N }`), parsed into
`pumasi_proto::vmnet::NetSpec`: up to 256 `NetRule`s, each a host name
(`*.name` too), an address or a CIDR range with an optional port or port
range, and a cap of 1 to 100000 Mbit/s. It travels outside the postcard
`JobSubmission` like the other 1.x additions: in `JobExt` with
`AdminOp::SubmitNet` / `CheckJobNet`, which a 1.17 control plane does not
know and so refuses, rather than dropping the list and running the job
with the whole internet. The control plane keeps it in `JobMeta::net`
(table `job_net`) and sends it in `TaskAssignment::net` (minor 10) only
for microVM runs; `Need::vm_net_rules` keeps such runs off agents below
`NET_MINOR`. Docker cannot narrow its bridge, so the job file refuses a
list with `executor = "docker"`, and `narrow_executor` makes an `image`
job with one a microVM. A schedule's record has no room for the list, so
`ScheduleSpec::validate` refuses it.

In the agent, `microvm::net::Gateway::start(spec)` wraps the base policy
(public addresses, not the host's own, not port 25) in a `Guard`: an
address passes when the base policy allows it and the list names it, or
DNS answered it for a listed name (`learn`, at most 4096 addresses, with
the ports the name's rules allow). The gateway's DNS answers names off the
list with NXDOMAIN. A cap is a token bucket per direction (`Meter`,
burst a quarter second of the rate, 32 KiB at least): TCP copies wait for
tokens, UDP datagrams over the budget are dropped.

### UDP and IPv6

smoltcp gains `proto-ipv6`. A UDP datagram from the guest to an address
other than the gateway's is taken off before smoltcp sees it: allowed
destinations get a host socket per flow (`open_udp`, 256 flows, closed
after 120 s idle), and replies are built into frames (`udp_frame`) with
the destination as their source; refused ones go to smoltcp, which
answers port unreachable. When the host has IPv6 (`host_has_ipv6`, a UDP
socket that can route to a public v6 address) the guest gets
`GuestNet::v6` (`fd00:5055:4d41::15/64`, gateway `::2`); the guest init
adds the address and default route with `SIOCSIFADDR` / `SIOCADDRT` on an
`AF_INET6` socket, with DAD and router advertisements off. A v6 failure is
logged and the task keeps IPv4. The gateway answers AAAA queries,
listens for v6 SYNs like v4 ones, and `public_v6` allows 2000::/3 minus
documentation, 6to4 and Teredo.

### Egress

`Meter` counts payload bytes the guest sent (`tx`) and received (`rx`)
on TCP and UDP to the outside; DNS to the gateway is not counted. After
the VM ends, `TaskIo::net_usage` holds the figure and the agent signs it
with its node key (`SignedNet`, domain `pumasi/receipt/net/v1`, bound to
the cluster and the task) in `ReportTail::net`. `settle_run` checks the
signature, caps the bytes at the job's cap or
`EGRESS_LINE_BYTES_PER_SEC` (10 Gbit/s) times the billed wall time (at
least a second) times two directions, prices them with
`egress_charge(bytes, rates.egress_gib)` (nothing when provider and
consumer are the same account), adds that to the receipt's exact
micro-CU and countersigns with `Receipt::countersign_full`. The receipt's
`egress: Option<EgressBilling>` is `#[serde(skip)]` so
`AdminResponse::Receipts` keeps its 1.17 layout; receipts with egress are
stored and exported as version 4 (`ReceiptV4`, cluster domain
`pumasi/receipt/cluster/v4`), which `AdminOp::ReceiptsFull` returns as
encoded blobs (`AdminClient::receipts` falls back to the old op).
`Receipt::verify` checks the node's signature on the egress part too.

### Firecracker on TAP devices

`microvm::tap` (Linux) creates `pmtap%d` through `/dev/net/tun`
(`IFF_TAP | IFF_NO_PI | IFF_VNET_HDR`, persistent, IPv6 off), hands its
name to Firecracker's `network-interfaces`, and bridges it to the gateway
on two threads: an `AF_PACKET` socket bound to the device reads what the
guest sent (skipping `PACKET_OUTGOING`) and writes what the gateway
answers, framed as QEMU's stream netdev frames are. The guest init turns
the card's offloads off (`SIOCETHTOOL`) so frames arrive whole and
checksummed. `tap::available` needs root and a working `/dev/net/tun`;
`net_vmm` picks QEMU when it is installed and TAP otherwise; devices left
by an earlier agent are removed at start.

### Images from the store

`Files::pull_image` remembers the digest each `(reference, arch)` resolved
to (`image_refs`) and tags each pulled image `imgc/<arch>/<digest>`
besides the job's `img/<owner>/<digest>`. The next pull of the reference
takes the cached collection when it is whole in the store
(`reuse_image`): a digest reference without asking the registry, a tag
reference within `IMAGE_REF_FRESH` (ten minutes) and after that once its
manifest resolves to the same digest. `prune_images` keeps 32
(`IMAGE_CACHE_MAX`) and drops those unused for a week. The `imgc/`
prefix is not one of the control plane's reconciled prefixes, so jobs
ending never drop it.

### Node cache quotas

`cache.rs` turns node labels into a `CachePolicy` (`cap` from
`cache=SIZE`, `per_account` from `cache.account=SIZE`) with the roots
queued tasks will mount (`queued_roots`: mounts and ready images, 4096 at
most), and every five seconds sends `ToAgent::Cache` to connected agents
of minor 10 whose policy changed. The agent's `NodeStore` records which
account each cached collection was fetched for (`charge`, from
`TaskAssignment::account`) and evicts in `eviction_order`: idle entries of
accounts over their share first, then the least recently used, kept
(queued) entries last, entries in use never.

## Phase 35: High availability and the remote API (1.19)

Release 1.19 lets the API and the CLI read from followers, keeps shared
limits and sign-in blocks across a failover, lets a replica that moved
put its new address in the membership, pushes `?wait=` and `logs -f`,
caps CPUs, memory and CU per job, and gets the dashboard's certificate
with ACME. The agent protocol and the stored layout (7) are unchanged;
the new data lives in meta records (`limits`, `job_caps`). New admin ops
are appended to `AdminOp` (`JobWait`, `LogsWait`, `JobCaps`,
`SetJobCaps`) and Raft messages to `RaftReq` (`Moved`, `ReadsMore`), so
a 1.18 replica or control plane drops what it cannot decode and clients
fall back to what 1.18 did.

### Reads from followers

The leader's 2-second push (`RaftReq::Reads`, 1.12) becomes
`RaftReq::ReadsMore`: the `ReadCache` plus a `ReadMore` with job views,
task details and executors for every job that is queued or running, or
that this leader saw end within `READ_JOBS_DONE_SECS` (600 s), up to
`READ_JOBS_TASKS` (20,000) tasks; the capacity of each account that has
a live submitter ticket (`READ_CAPACITY_ACCOUNTS`, 64); and node power.
`follower_may_answer` now admits `Status`, `Events`, `Metrics` with any
`since`, `Job { with_output: false }`, `TaskDetails`, `TaskExecutors`
and `NodePower`. `follower_answer` identifies the caller from the
follower's own copy of the access tables, answers from `ReadMore` (a
missing job or account capacity is `None`, which sends the call to the
leader), and runs the answer through `access::scope`, so a submitter
sees its own account's jobs only. Metrics history is read from the
follower's store (`monitor::stored_series`) only while `in_step` (its
applied index within 64 entries of its log); finished steps are
replicated, so it trails by one step. `AdminClient::read` sends
`FollowerRead(op)` to a replica the ticket names and falls back to the
leader; the CLI (`status`, `job`, `events`, `top` and its metrics) and the
API's GET endpoints use it.

### Limits that survive a failover

`Limits` (1.12) gains a dirty flag set by every call that changes a
count. The leader's 500 ms tick writes `LimitsCopy` every fourth tick
when it is dirty: `Buckets::copy` keeps buckets that are not full,
emptiest first, `Failures::copy` keeps blocks first, each kind capped at
`MAX_COPIED` (2,000), with ages relative to `at_unix_ms`. It goes through
`put_meta_record` on the replicating store, so it is one Raft entry per
2 seconds at most, not one per request. A new leader restores it right
after building its state: `Buckets::restore` and `Failures::restore`
keep the lower token level and the worse failure count or longer block of
the copy and of what it has counted itself, with the time since the copy
taken off.

### Replicas that move

`ha::moved(stored, now)` is true when the endpoint's current address
shares no direct socket address and no relay URL with the one in the
membership. A replica checks at start (each second for 30 tries, then
every `ADDRESS_EVERY`, 30 s): the leader calls `set_address` directly; a
follower sends `RaftReq::Moved { addr, unix_ms, sig }` to the leader (or
to any member, following the leader hint in `RaftResp::Moved`), signed
over `pumasi/replica-moved/v1\0 || postcard(addr) || unix_ms` with its
endpoint key. The leader checks that the address is the sender's own,
the signature, and that it is younger than `MOVED_MAX_AGE` (10 min),
then changes the membership with `ChangeMembers::SetNodes`; openraft
rebuilds the replication stream to the new address. The restarted
replica can time out and start an election before that; it then loses
or wins it like any other.

### Pushed waits

`Store` carries a `watch::Sender<u64>` bumped by `put_tasks` and by live
output (`monitor::on_logs`). `AdminOp::JobWait { id, wait_ms }` checks
the job, waits for a change, the deadline or shutdown, and checks again,
coalescing changes over 5 ms; `LogsWait` does the same for a task's
output from given offsets, answering once there is output, the run
ended or moved to another attempt. Both cap the wait at `MAX_WAIT_MS`
(90 s). `AdminClient::wait_job` and `wait_logs` try them and fall back to
polling (250 ms doubling to 2 s) against a 1.18 control plane, which
closes the stream on an op it does not know. The API's `?wait=` and the
new `logs?wait=`, `pumasi run` and `pumasi logs -f` use them.

### Caps per job

`JobCaps { cpus, memory_bytes, cu }` per account is kept in the meta
record `job_caps` and set with `SetJobCaps` (from `pumasi quota
--max-job-*`, `max_job_*` in `cluster.toml`, sent after `Apply`, the
dashboard's account page and the policy PATCH). Submission
(`State::submit_by` and the remote check) refuses a task whose CPUs (1
for WASM, else the vCPUs its `cpu_millis` round up to) or memory exceed
the cap, for every job of the account. The scheduler's `Usage` also
counts per job, so `within_quota` holds a job's runs to the caps.
After each settled run, `stop_at_cu_cap` compares the job's spending
with its cap and, once reached, fails the job's pending tasks with an
error, takes them off the queue and records a `job.cu_cap` event; runs
under way finish and are billed.

### ACME

`pumasi_dashboard::acme` drives RFC 8555 orders with the low-level
client of `tokio-rustls-acme` (directory, account, order, authorization,
challenge, finalize, certificate), with a CSR from `rcgen` and a fresh
P-256 key per certificate. TLS-ALPN-01: a `ResolvesServerCert` hands the
challenge certificate to a client that offers only `acme-tls/1` and the
current certificate to everyone else; `TlsListener` drops `acme-tls/1`
connections after the handshake. HTTP-01: an axum listener on
`--acme-http-listen` answers `/.well-known/acme-challenge/{token}` with
`token.thumbprint` (the RFC 7638 thumbprint of the account key) and
redirects the rest to HTTPS on one of the certificate's names. The
account key (per directory) and the certificate (per directory and set
of names) are kept under `<home>/acme/`; `Acme::run` renews 30 days
before expiry, checks every 12 hours, retries a failed order after 1
minute doubling to an hour, and swaps the certificate into the resolver.
`badNonce` answers are retried. CI runs Pebble with
`pebble-challtestsrv` as its DNS and orders with both challenges.

## Phase 36: Result checks (1.20)

Release 1.20 slips honeypot tasks with known answers into providers'
queues, times providers' disk and memory beside their CPU and every
figure again each day, and keeps a score per node that placement, `pumasi
node`, `pumasi score`, the dashboard and Prometheus (`pumasi_node_score`)
show. The stored layout (7) is unchanged: the policy, honeypots, runs,
per-node counters and held accounts live in meta records
(`verify_policy`, `honeypots`, `honeypot_runs`, `verify_nodes`,
`honeypot_held`). The agent protocol stays 14 and goes to minor 11
(`VERIFY_MINOR`): `ToAgent::DiskChallenge`, `ToAgent::MemoryChallenge`
and `FromAgent::ChallengeResult` are appended, so older agents are never
sent them. New admin ops are appended (`Verify`, `SetVerifyPolicy`,
`HoneypotAdd`, `HoneypotRemove`, `HoneypotRelease`, all answered with
`AdminResponse::Verify`). The code is `pumasi_proto::verify` (policy,
views, the score, challenge kernels, built-in honeypots) and
`pumasi_cluster::verify`.

### Honeypots

A honeypot is an ordinary job submitted with `submitted_by =
"honeypot"` and a random id, kept for one node (`VerifyState::pinned`;
other nodes refuse it with `Refusal::Kept`), with a 30-minute queue
timeout. `maybe_honeypot` runs after a provider's primary report when
the job's account is not the provider's: no honeypot is in flight for
that node, and `rand < VerifyPolicy::permille(trust_level)` (Owner and
Trusted use `trusted_permille`, a node with fewer than `NEW_UNTIL` (10)
passed checks and honeypots `new_permille`, one with a strike
`struck_permille`, others `provider_permille`). It copies the task's job
name, limits (fuel off, timeout at least 120 s), deterministic flag and
tolerations, and the executor the task ran with. The account's own
confirmed honeypots of that executor go first; otherwise a built-in one:
`builtin_wasm(seed)` (a WAT loop of 0.5 to 8 million rounds over a seeded
data segment printing 16 hex digits) or `builtin_shell(seed)` (`sh -c`
with a MINSTD-style loop, on `VerifyPolicy::image`). The answer is the
`output_digest` of exit 0, the expected stdout and the output files, the
same digest checks compare, so the report is compared without trusting
the node's own hash. Honeypot jobs skip `can_pay` (the account pays
whatever its balance), are filtered from `status_for` and `event()`, and
their modules and file bundles are kept by retention.

`add_honeypots(job, task)` copies up to 16 succeeded tasks (256
honeypots at most) of a job that is not confidential, uses no store,
private image, network rules, checkpoints or gangs; the copy keeps the
module hash, Docker spec, file bundle, limits, GPU request and the
task's input. `confirm_honeypot` submits it again at `Tier::Trusted`
under a new id (24-hour queue timeout) and marks it confirmed when the
digest matches, or records a problem when it does not, so only answers
that do not depend on the seed, the clock or the machine are used.

`on_honeypot_report` settles a run: a match counts as passed; an agent
error, a timeout or the node leaving is `Inconclusive` (no blame); a
mismatch forfeits the run (`forfeit`), adds a strike (`strike`, which
also takes the node's check rate to 1000 per mille), sets
`held[account] = now + hold_secs`, raises the `honeypot.failed` event
(critical) and the `honeypot` alert. `release_holds` skips holds of
accounts held this way until the time passes or `release_held` removes
it. The last 50 runs are kept for `pumasi honeypot list`.

### Disk and memory challenges

`want_verify_challenges` asks for both when a provider's benchmark
arrives, and `retime_due` asks for CPU, disk and memory again every
`retime_secs` (24 h). `drive_verify_challenges` sends one when the node is
online, idle (`verify_busy` refuses tasks as `Benchmarking` meanwhile),
not timing its CPU and not upgrading.

The disk challenge has three steps, each timed by the control plane
from sending to answer minus the connection's round trip: `Prepare {
bytes }` (the agent writes `bytes` of BLAKE3-XOF chunks derived from the
seed to `.pumasi-challenge.tmp` with O_DIRECT, at most `challenge_bytes`
(256 MiB) and a quarter of free space, and answers with the hash of each
chunk's last block fold), `Sequential` (reads the chunks in
`chunk_order(seed, nonce)` and folds every 4 KiB block) and `Random {
reads }` (follows `random_walk`, where each read's offset comes from the
previous block's fold, sized for `DISK_MS` at the claimed latency; the
agent removes the file only after it has sent this answer). Timed
speeds stop at `MAX_TIMED_DISK_MB_S` (20,000 MB/s). The
answers are checked off the state lock (`disk_folds` recomputes the
data). The memory challenge runs `memory_kernel(seed, bytes, passes)`
(three streams over `bytes`, `passes` sized for `MEMORY_MS` at the
claimed bandwidth). The agent's own benchmark folds its disk reads and
runs the same memory kernel (`BENCH_VERSION` 2), so honest figures match.
`apply_disk_check` and `apply_memory_check` keep the best timing of the
same claim; a claim over `INFLATED` (2) times the best timing (plus a
small allowance; for latency, the walk's mean per read against twice the
claimed median or twice the claimed 99th percentile, whichever is
larger, since a slow tail pulls the mean past the median) is timed again and on the second timing a strike with a
`perf.inflated` event, and a wrong answer a strike at once. A retiming
that falls by the monitor's `perf_drop_percent` raises `perf.drop`. On
providers `disk_label` is the lower of the timed and the claimed class,
and only while the stored check is correct and for the current claim.

### Score

`provider_score` combines uptime (online time over time seen, both
decayed with a 7-day half-life each tick, announced sleep skipped),
checks (`(passed + 1) * 1000 / (passed + 2 + 4 * strikes)` over checks
and honeypots passed; 1000 for owner and trusted machines) and completion
(runs that came back over runs that came back or were lost: the node
vanished with them, a forged receipt, an agent error) as `(uptime + 2 *
checks + completion) / 4`; a suspended node scores 0. `best_node` sorts
by spread group, own or trusted machine, `score / 100`, then free slots.
The counters are written every 5 minutes when they changed.

### Compatibility

A 1.19 control plane answers the new admin ops with an error, which the
CLI reports as "is the control plane older than 1.20?"; `pumasi node`
then leaves the score out. A 1.19 agent is never challenged: it keeps
its CPU timing, gets no `disk` label while it is a provider, and still
gets honeypots, which are ordinary tasks. Benchmark version 2 profiles
from upgraded agents do not raise `perf.drop` against version 1 ones.

## Phase 37: Cluster management (1.21)

Release 1.21 retries failed runs, reruns a job's tasks under the same
id, suspends and resumes jobs, asks running tasks for checkpoints on a
period, records every attempt with what its run used, and lets schedules
carry what 1.10 and 1.18 kept out of them. The code is
`pumasi_proto::attempt` (job file fields, `RetryPolicy`, `EndKind`,
`RunUse`, the views), `pumasi_cluster::runs` (the control plane's side)
and `pumasi_agent::usage` (measurement). The agent protocol stays 14 and
goes to minor 12 (`RUN_MINOR`); the stored layout (7) is unchanged.

### Wire and storage

`JobSubmission::run` (`JobRun`: the retry policy and
`checkpoint_every_ms`) is `#[serde(skip)]`, like `gpu_ext` and `net`; it
travels in `JobExt::run` (appended) through new admin ops a client sends
only when it is set (`SubmitRun`, `CheckJobRun`), which a 1.20 control
plane refuses. Schedules carry the job's `gpu_ext`, `net` and `run` as a
`ScheduleMore` in `SetScheduleMore` and, for `cluster.toml`,
`ApplySched` (each schedule's `ScheduleMore` by name); `AdminOp::joined`
turns all of them back into the plain op on the control plane.
`ScheduleSpec::more()`/`set_more()` split and rejoin them. Three tables
are appended: `JOB_RUN` (`JobRunRecord`: the job's `JobRun` and its
`Suspension`), `TASK_RUNS` (`TaskRunsRecord` per task) and
`SCHEDULE_MORE`; each write is replicated like the other tables.
`TaskAssignment::checkpoint_every_ms`, `ReportTail::usage` and
`FromAgent::Checkpointed { task, checkpoint }` are appended; the control
plane sends a run with `checkpoint_every` only to agents of minor 12
(`run_as` refuses older ones as `OldAgent`). New admin ops `JobRuns`,
`Rerun { id, which }`, `Suspend` and `Resume` answer
`AdminResponse::JobRuns(JobRunsView)`; viewers may read runs, and
submitters may act on their own account's jobs.

### Attempts and retries

`place` calls `attempt_started`, which appends an `AttemptRecord` (the
newest `MAX_ATTEMPT_RECORDS`, 50, are kept; older ones count in
`dropped`) and sets `PUMASI_RETRY` in the assignment's environment for
jobs with a retry policy. `on_primary_report` calls `on_run_ended`
first: it records the end (`EndKind::of(outcome)`, the run's wall time
and the usage that arrived in the report's tail, held in
`RunState::report_use` until then) and, when the job has retries left
and `retries_on(end)`, marks the attempt retried, bumps `retries` and
`spent`, and either pushes the run back to the queue at once or, after
`delay_before(n)` (`retry_delay` doubled per retry, at most an hour),
puts it in `RunState::delayed` (and `retry_at_ms`, so a restart keeps
it); `tick_retries` releases due ones and `need_for` skips a task whose
retry is not due (`run_held_back`). The task then stays `Pending` with
its last output, and the job does not end. `requeue` counts `spent` as
free attempts, so retries never use up `max_attempts`; it also ends the
attempt as `Lost` or, when the run was moved (preemption, drain,
suspension), `Moved` (`on_run_requeued`). `Need::avoid` lists the nodes
of the task's last failed attempts, and `best_node` sorts them last
before any other key, so a retry goes elsewhere when another node fits.
Gangs refuse retries in validation.

### Reruns and suspension

`rerun_job` takes the failed and cancelled tasks, or the named finished
ones, of a job whose `after` jobs are done: each goes back to `Pending`
without its output, stored output or checkpoint, its `retries` reset,
its earlier placements counted in `spent` and `rerun_next` set so the
next attempt is marked as a rerun; the job is no longer cancelled, and
when its store work had ended (`ext.finished`), its mounts are tagged
again through `after_submit`. `suspend_job` sets
`JobMeta::run.suspended`, drops the job's queue items and `evict`s its
running runs (a checkpoint first where the job keeps them, as for a
drain; these moves are free attempts); `need_for` then holds its tasks
back, `waiting_reason` reports the suspension and queue timeouts skip
it. `resume_job` clears it, restarts the queue timeout and queues the
pending tasks. `JobState` has no suspended state, so older clients still
decode the job.

### Periodic checkpoints

`checkpoint_every` needs checkpoints (and turns them on in the job
file), is 10 s to 24 h, and is refused for microVM jobs (an image job
with it is narrowed to Docker). The agent builds a `PeriodicCheckpoint`
(period, the job's grace period to answer, a scratch directory and a
channel) and `PeriodicState` steps it: after each period it puts
`/checkpoint/.pumasi-checkpoint` in place (Docker: a one-file tar through
`docker cp`; WASM: a file in the host directory preopened as
`/checkpoint`), polls every 500 ms until the task deletes it, then copies
`/checkpoint` out (without the request file) and hands the copy over;
a task that does not answer within the grace period is skipped until the
next period. A task in `start_task` pushes each copy to the file store
and sends `FromAgent::Checkpointed`; the server checks that the store
holds it and that it is within the checkpoint size limit, and
`on_checkpointed` keeps it with `save_checkpoint(..., announce = false)`
when the run is still that attempt. The next run of the task, wherever
and however it starts (a move, a lost node, a retry), gets the latest
checkpoint as in 1.9.

### What runs use

`usage::Sampler::docker` starts after `docker start`: it finds the
container's main process (`docker inspect`), then reads its cgroup every
500 ms, v2 (`cpu.stat` `usage_usec`, `memory.peak` or else
`memory.current`, `io.stat`) or v1 (`memory.max_usage_in_bytes`,
`cpuacct.usage`, `blkio.throttle.io_service_bytes`), and
`/proc/PID/net/dev` (every interface but loopback); figures only grow
(memory is the peak). Where it cannot see the cgroup (Docker Desktop,
the WSL distro) it runs `docker stats --no-stream` every 2 s and
integrates CPU percent over time. `Sampler::process(pid)` reads the
microVM's VMM process with sysinfo every 500 ms (CPU time, the highest
resident memory, disk bytes); the gateway's `NetCount` gives the
network. WASM runs read the CPU time of their blocking thread
(`CLOCK_THREAD_CPUTIME_ID`, `GetThreadTimes` on Windows) around the run
and the engine's peak linear memory. The agent sends the `RunUse` in the
report's tail; `note_use` keeps it while the run is still the node's.
`JobRunsView` sums every attempt's usage and gives each task's
`overasked` hints from its last measured attempt
(`attempt::overasked`: peak memory under a quarter of a limit of at
least 256 MiB; average CPUs under a quarter of at least one CPU asked
for, over at least 10 s).

### Compatibility

A 1.20 control plane refuses `SubmitRun`, `SetScheduleMore`,
`ApplySched` and the new ops; the CLI's `pumasi job` then shows what it
showed before, and `job rerun|suspend|resume` say a control plane before
1.21 has none of them. Jobs without retries, `checkpoint_every` or the
schedule extras use the old ops, so a 1.21 CLI still submits them to
1.20. A 1.20 agent reports no usage and gets no runs with
`checkpoint_every`.

## Phase 38: Monitoring (1.22)

Release 1.22 turns the power the nodes read since 1.15 into watt-hours
per run and per day, prices a node's days at its electricity price
against the CU its runs were worth, pauses a node that runs hot,
estimates a machine's earnings before it joins, lets Linux agents not
run as root read RAPL, sends alerts to Telegram, ntfy and email, and
keeps hourly metrics for months. The code is `pumasi_proto::energy`
(`RunEnergy`, `NodeEnergy`, the views, `Estimate`), `pumasi_agent::energy`
(the meter), `pumasi_cluster::energy` (days and the temperature pause)
and `pumasi_cluster::smtp`. The agent protocol stays 14, minor 12; the
stored layout (7) is unchanged.

### Wire and storage

Fields appended to a struct that is the last thing in its frame or
record use `wire::trailing`, a deserializer that gives the default when
the bytes end (an older writer) and is otherwise the field's own; an
older reader ignores what follows, as postcard does. That carries
`ReportTail::energy`, `TaskRunsRecord::energy` (per attempt) and
`JobRunsView::energy`/`total_energy`. New admin ops come last:
`Energy { days }`, `SetNodeEnergy { node, settings }` (both answer
`AdminResponse::Energy`) and `AlertsFull`. `WebhookFormat` gains
`Telegram`, `Ntfy` and `Email` at the end; the old `Alerts` op (and
`SetAlertPolicy`'s answer) shows them as `Json`, so a 1.21 client still
decodes the view, and 1.22 clients ask `AlertsFull` first. Two tables are
appended: `node_energy` (`NodeEnergy` by node id) and `energy_days`
(`DayRecord` by node id and local day: milliwatt-hours per local hour,
seconds measured, worth in micro-CU, earned milli-CU, runs), replicated
like the others. `cluster.toml` takes `electricity_price`,
`cheap_hours` and `max_temperature` under `[nodes.NAME]`;
`ApplySpec::energy` is `#[serde(skip)]` and the CLI sends each node's
settings with `SetNodeEnergy` after the apply, as it does caps per job.
Viewers and submitters may read `Energy`; changing settings is admin
only and audited as `node.energy`.

### Energy per run

The agent's metrics loop gives each 5 s sample to a `Meter`: CPU package
power (`NodeMetricsExtra::cpu_power_w`), each GPU's power, and the
machine's busy cores (CPU percent times its threads). A reading stands
for the time since the previous sample; gaps over 30 s are skipped. The
CPU's power is shared by CPU time: each run's CPU-time delta (read from
the same cgroup or process sampler that measures its usage, through a
`CpuFeed` the executor attaches) over the larger of the runs' sum and
the machine's busy cores, so other programs keep their share; a run
without a feed (WASM) counts as one busy core. A GPU's power is shared
equally among the runs holding it. `start` is called before the
executor runs and `finish` after the output streamer ends, so a run
shorter than a sample gets the latest reading for its length. The
result travels in `ReportTail::energy`; `note_energy` holds it until the
attempt ends and `attempt_ended` stores it with the attempt.

### Days, prices and earnings

`State::energy_sample` (from `on_metrics`) integrates the node's CPU and
GPU power the same way (gaps over a minute skipped, fractions of a
milliwatt-hour carried) into the hour of the control plane's local time,
and billing calls `energy_note_run` with what the run was worth (the
metered charge plus egress, also for runs on the consumer's own node,
which move no CU) and what the node's account earned. `flush_energy`
writes changed days with the monitor's flush and drops days older than
400 once a day. `energy_view` prices each day at the node's settings now
(`NodeEnergy::cost_mwon`: each hour at the cheap price when its hour is
inside the cheap range, else the normal price), with the node's latest
temperature and power.

### The temperature pause

`hot_sample` compares the hottest sensor of each sample with the node's
`max_temp_c`: over it for `HOT_HOLD_SECS` (60) pauses the node
(`hot_reason`, used by the refusal check after the node's own pause and
by `NodeView::paused`), logs `node.paused` and, when the agent's
`--on-pause` is `requeue`, moves its runs as for its other rules; under
it for as long, or the limit removed, resumes it (`node.resumed`). The
pause lives in memory: a control plane that restarts re-pauses after
another minute over the limit.

### Alert channels

`Notice::body` writes Telegram's `sendMessage` JSON (`chat_id` from the
URL, `text`), ntfy's JSON publish (`topic`, `title`, `message`, priority
5 for firing critical alerts, 4 for warnings, 3 for resolved, and tags)
posted to the server's root with basic auth from the URL's user, and a
plain-text email. `smtp::send` speaks SMTP itself: `smtp://` requires
STARTTLS unless the server is a loopback address, `smtps://` is TLS from
the start, credentials go only over TLS (or to loopback) with `AUTH
PLAIN` where offered, else `AUTH LOGIN`, and the message has a base64
body and an RFC 2047 subject, so it needs no 8BITMIME. TLS trusts the
same roots as registries.

### Hourly metrics

`--keep-metrics` adds a fourth tier (index 3, one point an hour) to each
node's series, kept for that long and stored like the others;
`metrics_view` serves it for a `--since` past `--metrics-retention`.
Off by default.

### Estimates and RAPL

`pumasi bench --estimate` runs the benchmark while a thread samples the
CPU package's power every second (the highest reading stands for full
load), asks the cluster's rates (`GetPolicy`, when a ticket is at hand,
else `CuRates::default()`) and detects the GPUs, then prints
`Estimate`: CU per hour for every vCPU at its billed score, the memory
less 2 GiB and the GPUs, and with `--price` the cost per hour and per
CU. `service rapl` writes `/etc/udev/rules.d/60-pumasi-rapl.rules`,
which on each `powercap` `intel-rapl:*` zone runs `chgrp GROUP` and
`chmod g+r` on its `energy_uj`, creates the group (`groupadd --system`),
reloads and triggers udev, and adds a user with `usermod -aG`; a system
`service install agent` (root) writes it too, and `--dry-run` prints it.

### Compatibility

A 1.21 agent reports no energy; a 1.21 control plane ignores the tail's
new field and refuses the new ops: `pumasi energy`, `node set
--electricity-price` and the like say the control plane is older than
1.22, `apply` refuses a file with those keys, `webhook add` of a new
format says so, and `pumasi job` shows what it did. 1.21 clients see
Telegram, ntfy and email webhooks as `json`. Replicas of 1.21 do not
know the two new tables, so a cluster with replicas upgrades them
together, as before.

## Phase 39: Dashboard (1.23)

Release 1.23 brings what was still CLI-only into the browser and sends
alerts to phones. A Checks page lists honeypots (made from a finished
job, removed), held earnings (released), the verify policy (edited) and
each node's score over time; the submit form takes retries; the
`cluster.toml` editor takes job files, `url_env` and prune; the Upgrade
panel uploads your own binaries for a rollout or a canary; and the
dashboard installs as a web app whose alerts arrive as Web Push notices.
The code is `pumasi_cluster::webpush` (RFC 8291 encryption, RFC 8292
VAPID), `pumasi_cluster::scores` (the hourly scores) and the dashboard's
`pages::checks`, `assets/sw.js` and `assets/manifest.webmanifest`. The
agent protocol stays 14, minor 12; the stored layout (7) is unchanged.

### Wire and storage

New admin ops come last: `ScoreHistory { days }` (answers
`AdminResponse::ScoreHistory`, a `ScoreSeries` per node: the hour's start
and the score), `PushKey` (the control plane's VAPID public key,
base64url) and `AlertsKnown { formats }`. `WebhookFormat` gains
`WebPush` at the end; `AlertsFull` keeps showing a 1.22 client the six
formats it knows and the rest as `Json`, and `AlertsKnown` takes the
number of formats the client knows (`WEBHOOK_FORMATS`, 7 now), so later
formats need no new op; 1.23 clients ask it first. One table is
appended: `score_days` (24 hourly scores by node id and UTC day,
`u16::MAX` for an hour without one), replicated like the others. The
VAPID key is a PKCS#8 P-256 key under the META key `vapid`, made by the
leader the first time a push subscription is added or the key is asked
for, so it moves with the store. Viewers may read `ScoreHistory`,
`PushKey` and `AlertsKnown`; submitters too.

### Scores over time

`record_scores` runs with the monitor's flush (every 15 s): the first
flush of a UTC hour stores every member's score (`provider_score`, the
one placement uses), and a node that joins later in the hour is stored
at the next flush. `flush_scores` writes the days that changed and drops
days older than 400 once a day. `score_history(days)` serves the current
members' points, oldest first; the Checks page draws them with the
energy charts' line chart (dates once the span is two days or more), and
`pumasi score --days N` prints a row per node with a block for each day (its lowest score).

### Web Push

A push subscription is a webhook of format `webpush` whose URL is the
push service's endpoint with the browser's keys in the fragment
(`ENDPOINT#p256dh=…&auth=…`, base64url; `https`, or `http` to a loopback
host for tests), so routing, tests, failure counts, silences and
removal are the webhooks'. Delivery encrypts the notice for the
subscription (`aes128gcm`: an ephemeral P-256 key, HKDF over the ECDH
secret and the subscription's auth secret, one record of up to 4096
bytes, longer bodies cut) and signs a VAPID token (ES256 JWT, audience
the endpoint's origin, 12 hours, subject the project's URL) sent as
`Authorization: vapid t=…, k=…`, with `TTL` (a day) and `Urgency: high`
for firing alerts. A 404 or 410 means the subscription ended and is
reported as the webhook's error. The notice is JSON (`title`, `body`,
`tag` per rule and subject, `status`, `level`, `url`), which the service
worker shows with `showNotification`; the same tag replaces the notice
when the alert resolves, and critical alerts stay until dismissed.
Clicking one opens Events.

The dashboard serves `/manifest.webmanifest` (standalone, icons of 192
and 512 pixels and an SVG one) and `/sw.js` from the root so the worker's
scope is the whole dashboard; the worker caches nothing. Events shows
admins a "Turn on notices on this device" button: it asks for notification permission,
subscribes with the control plane's public key and posts the
subscription to `/events/push`, which adds the webhook (named `phone`
unless named otherwise) and sends a test notice. Phones need HTTPS: a
dashboard reached through the tunnel or behind TLS. On iOS (16.4 or
later) the dashboard must first be added to the Home Screen and opened
from there.

### Checks page

`/checks` shows held accounts with a Release button (`HoneypotRelease`),
the score trend and table for 1, 7, 30 or 90 days, honeypots with their
state and a Remove button, the latest honeypot runs, a form that makes
honeypots from a job's succeeded tasks (also a button on a finished job's
page, up to 16 tasks), and for admins the verify policy as a form
(`SetVerifyPolicy` with only the changed fields). Its numbers are also
`GET /api/v1/scores?days=N`.

### The `cluster.toml` editor

The editor is a multipart form: the text, and files or a folder
attached with it. A schedule's `job` is a relative path among the
attached files (`ClusterFile::resolve_confined`: the path is checked like
a job's file paths and the job file and its inputs are read from the
attached tree only), so the dashboard host's own files are never read.
`url_env` reads only `PUMASI_` variables of the dashboard's environment.
Prune removes the schedules, webhooks and silences (those a
`cluster.toml` made) the file does not name; it needs a Preview of the same text first (the preview's hash comes
back in a hidden field), and both list what would be or was removed.
The export lists webhooks as `[webhooks.NAME] keep = true` with their
format and target in a comment, since their URLs carry secrets; `keep`
tables are left out of the apply but count as named for prune.

### Your own binaries

The Upgrade panel's "Roll out your own binaries" form uploads one or more
`pumasi` binaries: each is read for its target and version (the build
info `read_build_info` finds), hashed, sent in `RELEASE_CHUNK` pieces and
rolled out like `upgrade rollout FILES`, or to the checked canary nodes
with soak, task and hold settings like `--canary`. A binary that speaks
another protocol needs "even if it speaks another protocol" checked, as `--force` does.

### Jobs

The submit form's retries and "retry on" override the job file's
`retries`/`retry_on` (keeping its `retry_delay`); "retry on" alone is
refused.

### Compatibility

A 1.22 control plane refuses the new ops: the Checks page shows no
trend, `pumasi score --days` says the control plane is older than 1.23,
Events shows no push box, and `webhook add` of a `webpush` URL says
webpush came in 1.23. 1.22 clients see `webpush` webhooks as `json`.
Replicas of 1.22 do not know the new table, so a cluster with replicas
upgrades them together, as before.

## Phase 40: MicroVMs and old Intel Macs (1.24)

Release 1.24 lets network tasks start on warm guests, restores first
tasks from snapshots (Firecracker), gives waiting guests' memory back, passes
pings through the gateway, and reads fans. The code is in the agent's
`microvm::ctl` (QMP, Firecracker's API, the vz helper's balloon file),
`microvm::snap` (snapshots), `microvm::ping` (the host side of a ping),
`microvm::pool` and `microvm::net`, the guest's `init::snap_wait`, and
`sensors::smc::fans` and `sensors::hwmon_fans`. The agent protocol stays
14 and its minor goes to 13 (`FAN_MINOR`); the stored layout (7) is
unchanged.

### Warm guests with a network card

A warm guest's key (`PoolKey`) gains `net`. Where the main VMM gives VMs
a card itself (QEMU, vz) every warm guest boots with one, so a key is
always `net`; Firecracker makes a TAP device per guest, so only guests
booted for network tasks have one. The guest's gateway starts closed
(`Gateway::start_closed`): `Guard` holds the task's `NetSpec` behind a
lock, and while it is `None` every connection, datagram, ping and DNS
question is refused. `hand_over` opens it with the task's spec
(`Gateway::open`, which also resets the egress meter and the names the
guest learned) or leaves it closed for a task without a network, and the
run reports egress only from an open gateway, so a closed card costs
nothing.

### Memory given back

With a control channel (`VmSpec::ctl`), QEMU gets `-qmp unix:…` and a
`virtio-balloon` device with `deflate-on-oom=on`; Firecracker gets an API
socket and a balloon (`deflate_on_oom`, statistics every second); vz's
helper adds a `VZVirtioTraditionalMemoryBalloonDeviceConfiguration` and
reads its target from a `balloon` file next to its config. Sockets live
in `$TMPDIR/pumasi-vm/` under 20 hex digits, since Unix socket paths are
short. Once a warm guest says it is ready (`settle`), the agent sets its
memory to `IDLE_MIB` (80 MiB) unless a task is already waiting for it,
and `hand_over` sets it back to the full size before the task is
written. The pool charges a ballooned guest `IDLE_MIB`. Its budget, when
`WarmConfig::max_mem_mib` is 0 (the default), is half the machine plus a
reserve of max(1 GiB, a tenth): a guest boots only if free memory minus
the guests booting leaves its size and the reserve, and the tidier lets
the oldest waiting guest go while free memory is under the reserve.

### Snapshots

`Snapshots::open` (Linux; Firecracker, or QEMU without KVM, which with
KVM boots as fast as it restores; a pool, `snapshots` on and
`PUMASI_VM_SNAPSHOTS` not `0`) keys a directory under `snapshots/` by a
BLAKE3 hash of the format, the agent's version, the kernel, the guest
init's name and the VMM binary's path, size and modification time, and
removes other keys' directories older than a day. A snapshot is per
`SnapKey` (backend, CPUs, memory, card); six at most, the least used
removed first.

Making one: when a task finds no warm guest and no snapshot of its key,
the refill after it boots a guest in snap mode with placeholder disks
of the fixed sizes every warm guest's disks have (the image disk
lengthened sparsely to `IMAGE_BYTES`, 64 GiB, so it always matches; a
larger image boots cold). The guest finds its control disk by a header
(`SNAP_WAIT_MAGIC`), prints `SNAP_READY_LINE` and polls the disk with
`O_DIRECT`, having read nothing else. The agent then saves it:
Firecracker pauses it and `PUT /snapshot/create` (full), QEMU `stop` and
`migrate file:…`, polled until done; then the VMM is stopped. The
placeholders stay, because Firecracker reopens them on load.

Restoring: Firecracker starts with only its API socket, `PUT
/snapshot/load` (paused), `PATCH /drives/dN` to the task's real disks
and `PATCH /vm` to resume; QEMU starts with the same command line plus
`-incoming file:…` and gets `cont` once it is paused or `postmigrate`.
The control disk already holds the wake block (`WAKE_MAGIC` at
`ControlLayout::WAKE_AT`: the host's time in nanoseconds and 32 random
bytes), so the guest sets its clock, mixes the bytes in and reseeds the
kernel's generator (`RNDADDENTROPY`, `RNDRESEEDCRNG`), drops what it
cached of every disk (`BLKFLSBUF`), and carries on as a warm guest in
pool mode. A restore that fails marks snapshots broken for the agent's
run, and tasks boot cold.

### Pings

The gateway takes a guest's ICMP and ICMPv6 echo requests to any
address other than its own before smoltcp sees them. `Guard::allows_ping`
applies the address rules of TCP (port 0 for the base policy) and passes
an address that any allow-list rule names, whatever its port, or one the
guest learned through DNS. An allowed request goes to `ping::echo` on a
blocking thread (16 at once at most): an unprivileged ICMP datagram
socket, else a raw one, with `SO_RCVTIMEO`, matching the reply by source,
sequence, data and (except on Linux datagram sockets, which rewrite it)
identifier; on Windows `IcmpSendEcho` (IPv4). The reply goes back to the
guest as an echo reply from the address, and both directions are
metered. A refused request gets "administratively prohibited" (type 3
code 13; ICMPv6 type 1 code 1) at once, so a guest's `ping` fails fast.
The guest writes `ping_group_range` to "0 2147483647" for a task with a
network, so every user in it may ping.

### Fans

`MacSensors` gains `fans`: `smc::fans` reads `F{i}Ac`, `F{i}Mn` and
`F{i}Mx` for `i` below `FNum` (eight at most), decoded by type (`fpe2` on
Intel, `flt` on Apple Silicon). The Mac reader now opens the SMC on Apple
Silicon too, for the fan keys only. On Linux `hwmon_fans::read` collects
`name` and the `fan*` files of each `/sys/class/hwmon/hwmonN`, and
`hwmon_fans::fans` makes a `Fan` per `fanN_input` (label from
`fanN_label`, else the device's name and number); `parse_grep` reads the
same from `grep -r .` output, which is what `pumasi sensors --raw` prints
on Linux and what the tests record. The reader shows a hwmon fan only
once it has turned.

The sampler keeps the last fans; the agent sends `FromAgent::Fans`
(minor 13, only to a control plane of minor 13) between `Metrics` and
`MetricsExtra`, so they belong to that sample. The control plane keeps
them on the node's series (`on_fans`) and notes since when a fan has
stood at 0 rpm while the sample's hottest reading was at `FAN_HOT_C`
(80 °C) or more. `MetricsPush` gains `fans` at its end (a trailing
field, so older clients read the rest), which `top`, `metrics NODE` and
the dashboard's node page read. `wanted_alerts` fires `fan` (a warning,
`alert.fan`) after `FAN_STOPPED_SECS` (60 s) when the node's temperature
rule is on; it is in `ALERT_RULES`, so it can be silenced, and counted
in `pumasi_alerts_firing`.

### Compatibility

A 1.23 control plane never gets fans (the agent checks the minor), and
a 1.23 agent sends none, so its nodes show no fans and never fire `fan`.
A 1.23 CLI or dashboard reads a 1.24 `MetricsPush` without its fans.
Snapshots, warm network guests, the balloon and pings are agent-side
only and work with any control plane.

## Phase 41: GPUs (1.25)

Release 1.25 follows GPU tasks with GPU honeypots, measures what each run
did on its GPUs, watches NVIDIA GPUs' health and cordons a failing one,
and opens more WebGPU features. The shared types are in
`pumasi_proto::gpuwatch` (use per run, health events, views) and
`pumasi_proto::verify` (the GPU honeypots); the agent's code is in
`gpu::per_task` and `gpu::health`, the control plane's in `verify` and
`gpuhealth`. The agent protocol stays 14 and its minor goes to 14
(`GPU_HEALTH_MINOR`); the stored layout (7) is unchanged.

### GPU honeypots

`maybe_honeypot` sends an account's own honeypots first, as before. For
a task that asked for a GPU it otherwise picks a `BuiltinGpu`: `WebGpu`
for a wasm task, `Cuda` for a Docker task on a node with an NVIDIA GPU
Docker reaches (`cuda_honeypot_fits`, and the task did not ask for
another vendor), else the CPU honeypot. Both come from one seeded
computation, `GpuHoneypot::new(seed)`: per thread a start value from the
seed and the thread's index, `rounds` (64 to 255) of 32-bit multiplies,
adds, xors and rotations with seeded constants, and the threads (4,096
to 16,384) folded into one 64-bit value the job prints in hex.
`builtin_webgpu` is a WAT module that asks for an adapter, compiles the
WGSL from `gpu_honeypot_wgsl`, dispatches it on one storage buffer, reads
it back, folds it and prints it (exit 2 without a GPU, 3 when a GPU call
fails, the host's error on stderr). `builtin_cuda` is a `python3 -c`
script for `CUDA_HONEYPOT_IMAGE` (`python:3.12-slim` pinned by digest)
that loads `libcuda.so.1` with ctypes (the NVIDIA Container Toolkit
mounts it), JIT-compiles the PTX from `gpu_honeypot_ptx` (`sm_50`, plain
integer instructions), launches it and folds the result the same way.
The answer is `output_digest` of exit 0 and that stdout, so a run that
skips or fakes the GPU work, or an agent that alters results, fails it
like any honeypot. The tests run the PTX through a small interpreter and
the script against a stand-in `libcuda`, and the WebGPU module on
lavapipe (`executor::tests`, and the e2e gate in `cluster/tests/verify.rs`
with a cheating agent). The jobs sent as GPU honeypots are kept in the
meta record `honeypot_gpu` (`VerifyView::gpu_runs`). `HoneypotSend`
(`pumasi honeypot send`, `POST /api/v1/nodes/{node}/honeypot`, the
checks page) sends one to a node now, whatever its trust level, once
the node has none in flight. The WebGPU module is marked not
deterministic, since the cluster refuses deterministic GPU wasm jobs; it
uses integers only.

### GPU use per run

`GpuMeter` (the agent, like 1.22's energy `Meter`) holds each running
run's GPUs (`HeldGpu`: index, name, memory), its share (MPS's
`PUMASI_GPU_FRACTION`) and its `GpuPids`: the container's cgroup, which
the Docker usage sampler sets once it finds it (`cgroup.procs` is read
at each sample), and a WebGPU run's worker process, which `GpuState`
adds when it starts one. Every metrics sample (5 s) the metrics thread
asks `Sampler::gpu_processes` for each process's figures on each GPU
while any run holds one: NVML's running compute and graphics processes
(`nvmlProcessInfo_v2_t`, from the `_v3`, `_v2` or first calls) and
per-process utilization samples since the last call (Linux; NVIDIA),
DRM fdinfo (Linux; AMD, Intel and the rest: each client's engine time
against the last read, the busiest engine, and resident memory, by the
process holding the file; a client first seen counts all its time), and
the `GPU Engine` and `GPU Process Memory` counters of the same PDH query
as the metrics (Windows; every vendor; instances
`pid_N_luid_..._eng_M_engtype_X`). `GpuMeter::sample` adds, per run and
GPU, the busy part of the interval (since the run started) and the peak
of its processes' memory; and, side by side, the whole GPU's busy part
and memory above what the GPU used when the run started. `finish`
answers the processes' figures if they ever showed the run's processes,
else the whole GPU's if no other run held it (`GpuMeasure::Device`),
else nothing. The parsers are pure and tested on recorded NVML bytes,
fdinfo files and counter instances.

The `RunGpu` goes in the report's tail (`ReportTail::gpu`, last,
trailing), the control plane keeps it with the attempt
(`TaskRunsRecord::gpu`, last, trailing) and `JobRunsView::gpu` carries
it; `over_share` points out a run on part of a GPU whose peak memory was
over its share of the GPU's memory, or whose GPU time was more than its
share plus ten points over a run of ten seconds or more. The CLI's `job`
and the dashboard's job page show it.

### GPU health

`gpu::health::Watcher` (a thread, NVIDIA GPUs the cluster may use)
loads NVML on its own, registers for `nvmlEventTypeXidCriticalError`
where event sets exist (Linux) and waits on them a second at a time, and
every 5 s reads volatile ECC counts (corrected and uncorrected, where the
GPU has ECC), the clock event (throttle) reasons and the PCIe replay
counter. `Tracker::observe` turns readings into `GpuEventKind`s: what the
counters held when the agent started is not news; an uncorrected error
is reported at once, corrected errors and replays per hundred; a throttle
reason among `NOTABLE_THROTTLE` (hardware slowdown, thermal, power brake,
software thermal) once per ten minutes unless another joins, and its end
when its start was reported; a GPU that stops answering is `Lost`.
Events wait in `GpuEvents` (256 at most) and go with the metrics as
`FromAgent::GpuHealth` to a control plane of minor 14; the test hook
`Agent::gpu_events` pushes into the same queue.

`State::on_gpu_health` (module `gpuhealth`) takes events for the node's
known GPUs, stamps them with the control plane's clock, logs each as an
event (`gpu.xid`, `gpu.ecc`, `gpu.throttle`, `gpu.throttle_ended`,
`gpu.pcie`, `gpu.lost`; critical for hardware errors) and keeps the last
200. Hardware errors (`xid_is_hardware`, uncorrected ECC, lost) count
per GPU over `CORDON_WINDOW_SECS` (a day); at `CORDON_AFTER` (3) the GPU
is cordoned by `auto` (`gpu.cordoned`). Cordons are kept in the meta
record `gpu_cordons`, so they survive a restart and reach the replicas;
`GpuCordon` (`pumasi gpu cordon|uncordon`, the node's page, `POST
/api/v1/nodes/{node}/gpus/{gpu}/{action}`) sets or clears one, clearing
also forgets the errors. `pick_gpus` treats a cordoned GPU as taken
whole, so runs go to the node's other GPUs or other nodes; runs already
on it go on. The GPU's note in the status starts with the cordon, the
`gpu` alert (always on, in `ALERT_RULES`, so it can be silenced) names
the node's cordoned GPUs, and Prometheus has
`pumasi_node_gpus_cordoned`. A node that leaves takes its cordons with
it.

### WebGPU

The worker opens devices with `timestamp-query`, `float32-filterable`
and the BC, ETC2 and ASTC texture compression features where the adapter
has them (`WebGpuFeature`, seven now; a job asks with `features` under
`[gpu]` in `job.toml`).
`dispatch_timed` runs a dispatch between two timestamps and answers the
GPU time in nanoseconds (−1 and "this GPU has no timestamp-query"
without the feature); compressed textures are written and read in whole
blocks. A 1.25 agent sends a control plane before minor 14 only the
features it knows (`before_1_25`), signed again.

### Compatibility

A 1.24 control plane gets no health events (the agent checks the minor),
ignores the report tail's GPU use and the new features; a 1.24 agent
sends neither, so its runs show no GPU use and its GPUs are never
cordoned automatically (an admin can still cordon them). Records with GPU
use read on a 1.24 replica without it. Built-in GPU honeypots and
`HoneypotSend` need only the control plane; the WebGPU honeypot runs on
any agent with WebGPU, the CUDA one on any agent with the NVIDIA
Container Toolkit.

## Phase 42: the file store as folders, retention and sharing (1.26)

Release 1.26 serves the file store over WebDAV, keeps dataset versions
by a retention policy, lets an account share a dataset with others, caps
each dataset's share of node caches and lets the admin set the private
image cache. The shared types are in `pumasi_proto::datasets`; the
control plane's code is in `dsettings` (with `access`, `datasets` and
`retention`), the dashboard's WebDAV server in `dav` (with `dav::dom` for
its XML) and the CLI's commands in `store_cmd`. The agent protocol stays
14 and its minor goes to 15 (`DATASET_CACHE_MINOR`); the stored layout
(7) is unchanged: settings live in a new table, `ds_settings`, and the
image cache policy in the meta record `image_cache`.

### Dataset settings

`DatasetSettings` holds a dataset's retention (`Keep { versions, days }`),
its cache cap in bytes, its pinned versions and its shares (`Share {
account, write }`), keyed by dataset name in `ds_settings`; the row named
`""` (no dataset can have that name) holds the cluster's default
retention. Settings are by name rather than by version so they can be
set ahead of a dataset (an admin, `cluster.toml`). `SetStoreSettings`
takes a `DatasetPatch`: `keep` and `cache` as `Option<Option<_>>` (absent,
clear, set), pins as `(version, on)` with `None` meaning the latest
(resolved to a number before it is stored), shares as `(account,
Some(write) | None)`. Sharing needs an existing dataset and an account
other than the owner; at most 256 shares and 1,024 pins. When
`remove_datasets` takes a dataset's last version, `forget_ds_settings`
drops its shares and pins (a new dataset of the same name, perhaps
another account's, starts private) and keeps retention and the cache
cap. The owner is the account of the latest version (`dataset_owner`),
as storage billing already counted it.

### Retention

`Keep::victims` takes a dataset's versions (number, creation time,
pinned) and answers the ones to remove: those with `versions` newer
versions, and those older than `days`; the latest version and pinned
versions never. `keep_of` is the dataset's own `keep`, else the
cluster's default, else every version (as before 1.26). `tick_retention`
runs `prune_versions` once a minute when any retention is set; it goes
through `remove_datasets`, so tags, replicas and billing follow as for a
removal by hand, and the audit log records `store.prune` for `StorePrune`
calls (not the tick). `expire_jobs` (`--keep-jobs`) now also calls
`expire_job_datasets`, which removes the versions of `job-<id>` that job
made, except pinned ones; a job that wrote to a named dataset leaves it
alone. The S3 gateway's commit (`s3_commit`) keeps the version it
replaces when that version is pinned.

### Sharing

`access::readable_dataset` lets a submitter at a dataset its account
owns or one shared with it, and `writable_dataset` one it owns or holds
a write share of, answering the owner's account: `StoreCommit` and
`S3Commit` through a write share record the version as the owner's, who
pays for it. Mounts in submissions (`own_mounts`), `StoreOpen`,
`StoreFiles` and `StoreSettings` use the first; `SetStoreSettings` and
`StorePrune` of a named dataset need the owner (or an admin). Downloads
through a share bill egress to the reader's account. `scope_shared`
filters a submitter's `Datasets` and `StoreSettings` answers to its own
datasets and those shared with it, and hides the owner's other shares.
Since S3 and WebDAV act as the ticket a key was made from, both follow.

### WebDAV

`dav::routes` serves `/dav` on every dashboard, `--api-only` too. A
request signs in with HTTP Basic (or Bearer): a password that parses as
a ticket is checked like the API's (`auth::identify`); otherwise the user
name is taken as an S3 key id, and the dashboard signs a fixed string
with SigV4 for that key and asks the control plane (`S3Auth`), since only
the control plane holds key secrets. A sign-in is cached for four
minutes (`LOGIN_TTL`) by a hash of the header and signed in again when
the control plane forgets its credential (`Cred::relogin`); failures
count against the client's address as the dashboard's do, and an
unauthenticated request gets `401` with `WWW-Authenticate: Basic`.

Paths map onto the S3 gateway's model: `/dav/` lists the datasets the
caller may read, `/dav/NAME/` is the latest version's files, folders are
the paths between. Reads (`GET`, `HEAD`, ranges, `PROPFIND` with Depth 0
or 1; `infinity` is answered as 1) use the gateway's cached listings;
writes (`PUT`, `DELETE`, `COPY`, `MOVE`) build the new listing and commit
it with `s3::commit`, which replaces the version the gateway's previous
write made unless pinned, so saving a file repeatedly does not pile up
versions. A top-level `MKCOL` makes an empty dataset; `DELETE` of a
top-level folder removes the dataset unless a version is pinned. What a
dataset cannot hold stays in the dashboard's memory (at most 100,000 of
each): empty folders (24 hours without files, and the folder a delete or
move emptied), locks (`LOCK`/`UNLOCK`, exclusive and shared, depth 0 or
infinity, at most an hour, refreshed through `If`; a lock on an unmapped
URL makes an empty file) and dead properties (`PROPPATCH`, any namespace
but `DAV:`, written back with the namespaces they need by `dav::dom`).
`If` headers (tagged and untagged lists, `Not`, lock tokens and ETags)
are evaluated before writes (`412`), and a write to a locked resource
without its token is refused (`423`). macOS's `._*` and `.DS_Store` files
are answered as written and dropped. `OPTIONS` says `DAV: 1, 2` and
`MS-Author-Via: DAV` (Office and the Windows redirector want both).
`scripts/webdav.sh` runs litmus's basic, copymove, props, locks and http
suites against it, mounts it with davfs2 (whose 16 KiB buffer is too
small for newer kernels' 32 KiB reads: `buf_size 64`), copies with
rclone, and checks sharing and retention end to end;
`scripts/windows/webdav.ps1` maps it with `net use` through the WebClient
service (with `BasicAuthLevel` 2 for Basic over plain http) on the
Windows 11 Arm runner, whose WebClient is built in.
`pumasi store mount` prints those steps for the OS it runs on, with an
S3 key (`--create-key`) for Windows, whose credential dialog limits
password length.

### Cache caps and the image cache

`dataset_caches` lists each dataset with a cache cap and its versions'
collections; `tick_caches` sends the list as `ToAgent::CacheDatasets` to
agents of minor 15 when it changes (and not at all to one that never had
any). The agent's `Policy::datasets` adds a step to `eviction_order`
after the per-account one: a dataset over its cap loses its idle
collections oldest first. `ImageCachePolicy { max_images, max_bytes,
days }` replaces 1.18's fixed 32 images and 7 days; `files::prune_images`
reads it (sizes from the blob store for `max_bytes`) and
`set_image_policy` prunes at once when it changes.

### cluster.toml, the CLI and the dashboard

`[datasets.NAME]` takes `keep` (a table or the CLI's text), `cache` (a
size), `share` and `share_write` (accounts). `pumasi apply` reads each
listed dataset's settings, sends the difference (`DatasetApply::patch`,
which unshares accounts no longer listed) and leaves datasets not listed
alone. The CLI has `store keep|pin|unpin|share|unshare|cache|settings|
prune|images|mount`. The dashboard's dataset page shows the owner,
retention, cache cap, pins (with Pin and Unpin per version) and shares
with forms for the owner; the storage page has the default retention,
the image cache and every dataset with settings (admins) and the WebDAV
address. The JSON API has `GET`/`PATCH /api/v1/datasets/{name}/settings`,
`GET`/`PATCH /api/v1/storage/settings`, `PUT /api/v1/storage/images` and
`POST /api/v1/storage/prune`.

## Phase 43: Windows and Docker networks, a user agent, service logs (1.27)

Release 1.27 gives Docker jobs the allow lists, caps and billed egress
microVM jobs have had since 1.18, runs the Windows agent at sign-in
without administrator, and rotates every service's log. The agent's
Docker networks are in `docker_net`, the relay in the guest init's
`relay` module, the logs in the CLI's `logfile` and `eventlog`, and the
user agent in `service::user_session`. The agent protocol stays 14 and its
minor goes to 16 (`DOCKER_NET_MINOR`); the stored layout (7) is unchanged.

### Docker networks through the gateway

Docker's networks are all or nothing: a bridge reaches what the host
reaches, its LAN included. A Docker run whose job has an allow list or a
cap now uses the microVMs' user-space gateway instead (`microvm::net`),
so the policy (public addresses only, never the host, never port 25, the
list on top), the token buckets of the cap and the counting that goes on
the receipt are the same code.

The agent never touches the host's network for it, which is what lets
the same path work with the Pumasi WSL distro (phase 27), where the
agent is a Windows process and the containers live in a Linux VM only a
hidden account may enter: everything goes through the Docker CLI.

1. A helper container starts first: `docker run -i --rm --network none
   --cap-drop ALL --cap-add NET_ADMIN --device /dev/net/tun
   --log-driver none`, named after the task's container with `-net`.
   Its image is the guest init alone (`docker import` of a one-file tar,
   tagged `pumasi-net:<hash>` after the binary, made once per agent
   version), and its entrypoint is the guest init's relay mode
   (`pumasi-guest net-relay SPEC`).
2. The relay makes a TAP device `eth0` (no offloads, so frames come whole
   with their checksums, as from QEMU) in the container's namespace, sets
   the guest's MAC, address, route and IPv6 when the host has it, writes
   `nameserver 10.0.2.2` to `/etc/resolv.conf`, prints `PMNETUP\n`, and
   then carries frames over its standard input and output in QEMU's
   stream framing.
3. The agent starts a gateway for the run's `NetSpec` and copies the
   helper's output to it and its input back. Logging is off for the
   helper, so frames are written nowhere.
4. The task's container is created with `--network container:HELPER`. It
   shares the helper's namespace, and with it the resolv.conf; it gets
   Docker's default capabilities, without `NET_ADMIN`, so it cannot change
   the card, and everything it sends reaches only the gateway.
5. When the run ends the helper is removed with the container, and what
   the gateway counted is signed by the node (`SignedNet`) for the
   receipt, as for microVMs.

At start (and whenever Docker comes back) the agent checks the daemon:
Podman, Docker Desktop and rootless Docker are refused (Docker Desktop's
VM is not Pumasi's, and a rootless daemon cannot hand containers the TUN
device), a daemon of another CPU is refused (the guest init is the
agent's CPU's), and a probe run of the helper (`net-relay --probe`) must
make a device. The result goes to the control plane in
`FromAgent::DockerNet` after each `FromAgent::Executors`. The control
plane keeps it per connection (`NodeRuntime::docker_net`), gives the node
the label `docker.net=true` when it worked, and places a Docker run with
an allow list only there (`Refusal::DockerNet` says why not elsewhere);
an `image` job with a list is no longer narrowed to microVMs, and runs as
Docker where the node allows it. Jobs with `network = true` and no list
or cap keep Docker's bridge.

### The Windows agent without administrator

`pumasi service install --user` on Windows writes `Pumasi agent` in the
current user's `Run` key (`HKCU\...\CurrentVersion\Run`), which needs no
administrator, unlike a Windows service or a scheduled task with a
sign-in trigger. It names `pumasi --home HOME service run --role agent
--user-session`: a small supervisor that frees the console Windows opens
for it, writes `agent/user-session.pid`, and runs the agent in a child
(`--user-child`) without a window. The child reads `agent.toml` like the
service and exits with the restart code after an upgrade or a rollback;
the supervisor starts it again from the same path, which then holds the
new binary, and restarts it after a crash (three times an hour, then
every ten minutes). `service uninstall`, `restart` and `set` leave
`agent/user-session.stop`, which the child watches for, and end the
process tree after the usual grace period if it is still there. Without
`--user` or `--system`, the service commands use the user agent when it
is the only one installed. Only the agent installs this way.

### Service logs

systemd services keep logging to the journal, which caps itself. The
others write `HOME/logs/ROLE.log`, which grew without bound: launchd
points the service's output there, and the Windows service writes it.
Now every one rotates at 10 MiB (`PUMASI_LOG_MAX_MB`), keeping three old
files (`ROLE.log.1` to `.3`): the Windows service and the user agent log
through a writer that rotates before a write would pass the cap, and a
launchd service moves its standard output and error onto a file of its
own (`dup2`) that a thread swaps once it is past the cap. `pumasi
service logs [ROLE] [-f] [-n N]` runs `journalctl` for systemd units and
reads the file (and its rotated ones) elsewhere, following it across a
rotation.

On Windows the services also write the Application log, source `Pumasi`,
with `eventcreate` (which registers the source the first time, as an
administrator): started (1), stopped (2), upgraded (3), rolled back (4,
a warning), failed (5, an error) and restarting with new settings (6).

## Phase 44: leadership transfer, signed releases, upgrades across protocols (1.28)

Release 1.28 moves the control plane to openraft 0.10 and uses its
leadership transfer, lets a rollout change the agent protocol, signs
releases, keeps saved tickets following the replicas, replaces chrono
with jiff, gives SCIM a way to grant access, and adds ACME DNS-01. The
agent protocol stays 14 (minor 16) and the stored layout 7.

### openraft 0.10, and talking to 1.27

`cluster/src/ha.rs` implements 0.10's storage traits on the same redb
tables: `RaftLogStorage` (with `truncate_after`, and appends acknowledged
through `IOFlushed` after the commit) and `RaftStateMachine` (one write
transaction per batch of applied entries, responders answered after it
commits). The entries, vote, membership, log ids and snapshot metadata
encode as in 0.9 (postcard), so a 1.27 store opens unchanged; the test
`stored_state_from_1_27_opens` writes one with openraft 0.9 (a
dev-dependency) and reads it back.

Replicas speak the 0.9 wire layout. The network uses the
`openraft-legacy` crate's v1 `RaftNetwork` (whole snapshots in chunks,
as 0.9 sent them) through its adapter; `RaftReq::Vote` carries a
`VoteV1 { vote, last_log_id }` mirror of 0.9's vote request, because
0.10's has a `leadership_transfer_from` field that would shift postcard's
positional encoding, and responses carry errors as strings, since the
error types differ between the versions (the `Ok` sides are unchanged).
Pre-vote stays off (0.9 had none). New variants go at the end:
`TransferLeader` and `VoteTransfer` (a vote request that says it comes
from a transfer), which only 1.28 replicas send. The test
`raft_messages_cross_versions` encodes each message with one version's
types and decodes it with the other's, both ways.

`Shared::step_down` picks a target (`Ha::transfer_target`: the voting
follower with the highest matched index seen in the last 3 s, or the one
`--to` names by id prefix), sets `stepping_down` so the lead loop does
not take the services back when it sees itself lead for a moment, calls
`trigger().transfer_leader`, and waits up to 10 s for another replica to
lead. If it fails while this replica still leads, the services restart
(writes made during the attempt were turned away). `may_restart` calls
it for a leader whose turn has come in a rolling upgrade (more than one
member), so the replica restarts as a follower; `AdminOp::HaStepDown`
and `pumasi ha step-down [--to ID]` call it by hand. `compact()` now
triggers the snapshot again every 3 s until one covers the applied
index: 0.10 ignores a trigger while a snapshot is being built.

### Upgrades across a protocol change

`State` has a `protocol` (the agent protocol it speaks: `PROTOCOL_VERSION`,
or a stand-in from `ClusterConfig::protocol` in tests). `start_rollout`
refuses an older protocol without `--force` as before, and takes a newer
one when the rollout has a binary for the control plane's own target
(`Target::host()`) at that protocol or newer, without canaries.
`waits_for_control_plane` is true for a node whose release speaks a newer
protocol than the control plane: `drive_rollout` neither offers it nor
drains for it, its state stays `Waiting`, and `agents_settled` (which the
replicas' turns wait for) leaves it out. The replicas then restart into
the new binary one at a time and the leader last, handing over; once a
replica that speaks the new protocol leads, the agents' releases are no
longer newer than it and the rollout carries on. The hello check accepts
agents from `MIN_AGENT_PROTOCOL` up to the protocol spoken, so the old
agents reconnect to the new control plane. The e2e test
`a_newer_protocol_upgrades_the_control_plane_first` starts the control
plane again with `protocol = PROTOCOL_VERSION + 1` and watches the agent
upgrade only then. The CLI and the dashboard leave a newer protocol to
the control plane to judge.

### Signed releases

`proto/src/signing.rs` defines the documents and their checks; see
[release-signatures.md](release-signatures.md) for the operator's side.

- `release.json` is `{"signed": BASE64(payload), "signatures": [{"key":
  HEX, "sig": BASE64}]}` around a payload `{"type": "pumasi-release",
  "tag", "sums_sha256", "issued_unix", "expires_unix"}`. Signing the
  payload's bytes as they are, rather than a canonical JSON form, means
  any JSON library reads it and nothing needs to be canonicalized. The
  signed message is `pumasi/signed/v1\0` followed by those bytes.
- `keys.json` has the same wrapper around `{"type": "pumasi-keys",
  "keys": [HEX...], "expires_unix"}`; signed by a trusted key and not
  expired, it adds its keys to the trusted set (rotation: the old key
  signs the new one, and the new key signs releases from then on).
- `check_release` needs a signature by a trusted key on the release
  payload, the payload's tag to be the release asked for, its digest to
  be that of the `SHA256SUMS` downloaded, and, when the newest release
  is wanted (`fresh`), an expiry in the future. Expiry is not checked
  for a named tag: an old release asked for by name is still that
  release.

The trusted keys are built in: `proto/build.rs` reads
`PUMASI_RELEASE_PUBKEY` (hex, comma-separated) and passes them to the
crate as `PUMASI_RELEASE_KEYS`; `builtin_keys()` parses them, and
`ClusterConfig::release_keys` defaults to them. An empty set (a build
without a key) takes releases unsigned, as before. `latest::fetch_release`
reads `release.json` and `keys.json` (404 means absent) after
`SHA256SUMS` and checks before any binary is fetched.

The release workflow's `key` job derives the public key from the
`PUMASI_RELEASE_KEY` secret with `openssl`; the build jobs bake it in;
`publish` fills it into `install.sh` and `install.ps1`
(`@PUMASI_RELEASE_PUBKEY@`), signs with `scripts/sign-release.sh`
(openssl only: `pkeyutl -sign -rawin` on the domain-separated payload),
attaches `keys.json` when `release/keys.json` is committed, and verifies
the result with the Linux binary it just built (`pumasi release verify`).
`resign.yml` runs weekly and signs the newest release's `release.json`
again with a fresh expiry, only when it was signed. `install.sh` checks
with an installed pumasi's `release verify` when there is one, else with
`openssl` (the DER public key is the fixed 12-byte prefix and the key),
else says it could not; `install.ps1` checks only with an installed
pumasi. `scripts/ci/signed-install.sh` and a Windows CI step exercise
both with a throwaway key.

### Tickets that follow the cluster

`AdminOp::Replicas` (any ticket) answers what a ticket made now would
name (`ticket_addrs`). `AdminClient::follow_replicas` asks it, puts those
addresses first in its own candidate list (keeping the others last), and
returns the ticket with them when they differ. The CLI's `connect_admin`
calls it when the ticket came from a file other than the local control
plane's own and the file was last checked over 10 minutes ago, and
rewrites the file (write, then rename; rewritten even when unchanged, so
its time says when it was checked). `pumasi ui` does the same for its
ticket file, and the dashboard's backend asks every 5 minutes so its
reconnects go to the replicas where they are. Agents already received
`ToAgent::Replicas`; they now store that list in place of the old one,
so replicas that left are dropped.

### jiff

Cron schedules (`Cron::next_after`) walk a `jiff::civil::DateTime` and
turn each candidate into an instant with `earliest`, which skips a
daylight saving gap and takes the first of a fold, as chrono's
`earliest()` did; time zones come from `jiff::tz::TimeZone::get` with
the database built in (`tzdb-bundle-always`), so a scratch container
without `/usr/share/zoneinfo` still knows `Asia/Seoul`. `parse_until`
reads instants with an offset through jiff's ISO 8601 parser and local
times through `TimeZone::system()`. The rest (energy days, HTTP and S3
dates, log stamps) are format changes.

### SCIM gives access

`State::with_scim` adds to a signing-in identity the names (display
name, id, external id) of the SCIM groups an active provisioned person
matching it is in, before `role_for`. A rule's submitter account may be
`@user` (`PERSONAL_ACCOUNT`): `resolve_role` replaces it with the
person's own account, made on first use by `personal_account`: the name
without its prefix and domain, lower-cased, other characters as `-`, at
most 26 characters, with `-2`, `-3`... when an account or another person
has it. The map from person (`sso:<userName>` for provisioned people,
else the ticket name) to account is kept in the meta record
`personal_accounts`, replicated like any write. `save_user` and
`save_group` call `scim_provision` for the people they touch, which makes
the account as soon as a rule gives one. `AdminOp::ScimAccess` (admins)
lists the role each provisioned person gets now. Since group membership
pushed over SCIM now grants roles, a leaked SCIM token is worth more
than before (threat model).

### ACME DNS-01

`dashboard/src/acme_dns.rs` adds `Challenge::Dns` with two providers.
Cloudflare: the zone is the longest parent of the record name that
`GET /zones?name=` finds for the token, records are added with `POST
/zones/{id}/dns_records` and removed by id. RFC 2136: an UPDATE message
(opcode 5; zone section with the zone's SOA, one update record: class IN
with a TTL of 60 to add, class NONE and TTL 0 to delete that one record)
signed with TSIG HMAC-SHA256 (RFC 8945: the MAC over the message and the
TSIG variables, then the TSIG record appended), sent over UDP with
retries, and the answer's response code checked. Records go at
`_acme-challenge.<name>` (a wildcard's base name), with the value
base64url(SHA-256(token.thumbprint)); a name and its wildcard put two
records under one name, both kept. Every answer is put in place before
the CA is asked to look, after `--acme-dns-wait`, and removed when the
order ends however it ends. A wildcard name requires DNS-01. The Pebble
test runs stand-ins: an axum Cloudflare API and a UDP server that checks
the TSIG MAC, both writing into pebble-challtestsrv, whose DNS Pebble
queries.

## Not yet

- Remote API: ACME has no DNS-01 (no wildcard certificates) and no
  external account binding; the CLI behind a proxy needs one that passes
  WebSocket after CONNECT; shared limits need dashboards run with the
  admin ticket, and a crash can lose their last 2 seconds; a job can go
  over its CU cap by the runs under way when it reached it.

- File store: WebDAV keeps empty folders, locks and properties clients
  set in the dashboard's memory (gone when it restarts, not shared
  between two dashboards); a WebDAV write rewrites the whole dataset
  version's listing, so a folder of many thousands of files written one
  by one is slow; shares are per dataset, not per folder, and a dataset
  that loses its last version loses its shares and pins.
- GPUs: Intel and Apple GPUs are used only through WebGPU; AMD GPUs are
  measured and challenged over WebGPU, so an agent without a WebGPU
  adapter for them (no Vulkan driver) still estimates them; passthrough is
  NVIDIA-only and untested in CI; parts of GPUs get a memory limit only
  under MPS (Linux, root agent, Volta or newer, root containers) and
  otherwise share memory on trust, and are Docker-only; vGPU is not
  handled.
- MicroVM network: ICMP echo only (IPv4 only from Windows hosts); allow
  lists and caps for Docker only with the Docker engine (not Docker
  Desktop, Podman or rootless Docker, 1.27); IPv6 only where the host has it; egress is
  the node's signed figure; Firecracker without QEMU has a network only
  when the agent runs as root.
- Cluster management: WASM tasks are stopped without warning when they
  move, keeping what they saved so far; microVM tasks checkpoint only
  when they move (no `checkpoint_every`), so a machine that dies without
  notice loses their progress since the last move; gangs have no
  retries; affinity sees only running tasks of the same account; CPU
  quotas count whole CPUs a run asks for, not what it uses (which runs
  now report); Docker usage off Linux is sampled every 2 s.
- Monitoring: live microVM output covers what the result keeps (4 MiB a
  stream), through the output disk on Firecracker and QEMU and as fast as
  the console carries it on vz; Windows GPUs report a
  temperature but no power, and Linux CPU package power needs an agent
  that can read RAPL (root, or `service rapl`); energy per run shares a
  GPU equally among its runs and counts a WASM run as one busy core;
  DRM fdinfo sees only processes the agent may read;
  Windows desktops without a hardware monitor (LibreHardwareMonitor, Open
  Hardware Monitor, HWiNFO) often have no temperature (few boards fill in
  ACPI thermal zones), and the monitors start with a sign-in.
- Dashboard: the `cluster.toml` editor shows only the silences a 1.17
  or later `cluster.toml` made (older ones once the file is applied
  again), and prune keeps webhooks only through `keep = true` tables
  (the export writes them); node settings need an agent run as a service
  (1.4 or later) that is online; push notices need HTTPS (the tunnel or
  TLS) and, on iOS, the dashboard added to the Home Screen; the
  notification permission and subscription are per browser, so each
  device is turned on from its own browser.
- WebGPU: a task's adapters come from one node, optional features are
  limited to `shader-f16` and subgroups, and WebGPU tasks are core
  modules only (no `wasi:webgpu` components until Wasmtime runs them).
- Confidential tier: no NVIDIA confidential computing (no GPUs in
  confidential jobs), no network, x86-64 only, no encrypted scratch disk,
  no minimum SEV-SNP TCB policy or RTMR0 pinning, leases lost on a
  restart or failover, and real SEV-SNP and TDX hosts checked by hand only
  (CI uses the test stand-in and recorded reports).
- Roadmap: phases 20 to 38 are done and 39 to 45 (1.23 to 1.29) are
  planned ([roadmap.md](roadmap.md));
  phases 18 and 19 (the hub and buying CU) are on hold.
- Phase 17 leftovers: SCIM makes personal accounts and its groups count
  at sign-in (1.28), but it makes no tickets (people still get one when
  they sign in), filters support only `eq` and `and`, no SAML (1.2 added the
  control plane's service installer, `pumasi service install cluster`). 1.0 was tagged after a green
  long-checks run on the tagged commit. The internal security review is done (threat
  model, "Internal review for 1.0"); no third-party audit yet.
- Windows: Hyper-V HCS as a faster backend waits for real-PC timings
  (`scripts/windows/boot-times.ps1`), and binaries are unsigned until
  SignPath Foundation approves the project (both unchanged in 1.27). The
  user agent (1.27) starts only at sign-in and may flash a console window
  then.
- Upgrades across an agent protocol change (1.28) need the control
  plane's own binary in the rollout and no canaries; a leader that cannot
  hand leadership over (no up-to-date follower answers) still restarts
  and lets the others elect one.
- Release signatures (1.28) start with the first release built after the
  owner sets `PUMASI_RELEASE_KEY`; `install.ps1` checks them only with an
  installed pumasi 1.28 or newer; they are one Ed25519 signature, not
  TUF's roles and thresholds.
- High availability: followers answer jobs only while they are active
  or ended within ten minutes of a leader that saw them (older jobs and
  task output come from the leader), and metrics history only while they
  are in step; a replica that moved updates its address itself, and
  saved tickets follow it (1.28) once the CLI or dashboard that keeps
  them talks to the cluster; a ticket pasted somewhere else does not.
- CU cannot be bought or exchanged, and there is no platform fee; both
  belong to the hub.
- Result checks: honeypots catch a provider that is often wrong, not one
  that cheats on a few tasks; they follow a real task, which a watchful
  provider could notice; built-in GPU ones exist for WebGPU and Docker on
  NVIDIA only, built-in Docker and microVM ones use one image, and account
  honeypots cannot use the file store.
  The disk challenge proves the work, not where the data was (an agent
  modified to keep it in memory passes), and needs direct I/O; the
  score's counters can lose 5 minutes in a failover.
- MicroVM: tasks with GPUs boot cold, and so do first tasks outside
  Firecracker (QEMU snapshots only without KVM, 1.24);
  Firecracker's snapshots and its warm guests for tasks without a network
  have no card; QEMU on Windows has no balloon, and vz's is not read
  back; warm guests under Virtualization.framework and WHPX are checked
  on real machines only.
