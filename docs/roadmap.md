# Roadmap after 1.3

Phases 1 to 17 (self-hosting 1.0) are done, and the 1.1 to 1.3 releases
fixed what the first weeks of real use found: a five-machine home cluster
of Windows PCs (one with an RTX 3080), a control-plane-only PC, a 2014
iMac on Big Sur, and Claude's cloud sessions using it through the HTTP
API. Phases 18 and 19 (the hub, Madang, and buying CU) are **on hold**
until the project owner asks for them; nothing below depends on them.

Phases 20 to 28 (1.4 to 1.12) covered what was missing in the scope the
project set itself: GPUs, Windows, old Intel Macs, the file store,
k8s-style cluster management, the dashboard and monitoring. Most items
came from the issues filed from real use, the "Not yet" list in
[architecture.md](architecture.md) and the README's known gaps; the order
put first what the home cluster runs into every day.

Phases 29 to 36 (1.13 to 1.20) take what those phases left over, in the
same scope, plus the parts of the research that are still open: result
checks for work that is not deterministic ("honeypot" tasks), disk and
memory figures that are challenged like the CPU's, and upgrades that
reach the control plane itself. There were no open issues when they were
planned (2026-11-15); the sources are each phase's "what differs from the
plan", the "Not yet" list, the handoffs' leftovers (two CI flakes, the
HCS measurement, signing) and the research's recommendations. The order
again starts with what the home cluster meets every day (upgrading the
control plane by hand, the iMac's slow microVMs) and ends with what
matters once outside providers are invited.

Phases 37 to 45 (1.21 to 1.29) were planned on 2026-11-18, again with
no open issues, from the same kinds of sources: what phases 29 to 36 left
(schedules without allow lists, Docker without them, honeypots that
follow a pattern, the HCS numbers and SignPath still outside), the "Not
yet" list, and the research's recommendations that are still open (show
providers what they earn against what their power costs, keep part of
their earnings as a deposit, signed releases with update metadata in the
spirit of TUF). The scope is the same seven areas; the order starts with
what the home cluster meets every day (a task that fails once fails the
job, a PC that loses power loses the work, nobody knows what a task
really used or what the electricity cost) and again ends with what
matters once outside providers are invited.

Each phase is one pull request (or a few), ends in a minor release, and
has a gate: what CI checks and what the owner checks by hand on real
machines.

| Phase | Release | Scope | Status |
| --- | --- | --- | --- |
| 20 | 1.4 | Issues from real use: account policies and agent options without a terminal, task timings and names | done |
| 21 | 1.5 | Machines that sleep and machines without Docker | done |
| 22 | 1.6 | Monitoring: live microVM output, every GPU and temperature, node-to-node network | done |
| 23 | 1.7 | Dashboard: change settings in the browser, sessions that survive restarts, canary rollouts | done |
| 24 | 1.8 | File store on several machines and an S3-compatible gateway | done |
| 25 | 1.9 | Scheduling: gangs, affinity, CPU and memory quotas, checkpoints | done |
| 26 | 1.10 | GPUs: WebGPU timeouts and checks, AMD, shared GPUs | done |
| 27 | 1.11 | Windows: Docker without Docker Desktop, ARM64 microVMs | done |
| 28 | 1.12 | Operations: limits, audit log pruning, SCIM, the CLI behind an HTTPS proxy | done |
| 29 | 1.13 | Upgrades that reach the control plane, and the flaky checks | done |
| 30 | 1.14 | Old Intel Macs: faster microVMs, microVM checkpoints, Mac sensors | done |
| 31 | 1.15 | Monitoring and the dashboard: what 1.6 and 1.7 left in the CLI | done |
| 32 | 1.16 | GPUs: enforced memory for parts of GPUs, drawing over WebGPU, several adapters | done |
| 33 | 1.17 | Windows: HCS if it is faster, signed binaries, a cleaner WSL Docker | done |
| 34 | 1.18 | File store and microVM networks: node caches, images from the store, UDP and allow lists | done |
| 35 | 1.19 | High availability and the remote API: reads from followers, limits that survive a failover, ACME | done |
| 36 | 1.20 | Result checks: honeypot tasks, disk and memory challenges, re-benchmarks | done |
| 37 | 1.21 | Cluster management: retries, reruns, suspended jobs, periodic checkpoints, what tasks really use | done |
| 38 | 1.22 | Monitoring: energy per task, electricity against earnings, pausing when hot, more alert channels | done |
| 39 | 1.23 | Dashboard: what is still CLI-only, and alerts pushed to the phone | done |
| 40 | 1.24 | MicroVMs and old Intel Macs: warm guests with networks, snapshots, memory given back, fans | done |
| 41 | 1.25 | GPUs: built-in GPU honeypots, what each task uses, GPU health | done |
| 42 | 1.26 | File store: datasets as folders on your machine, retention, sharing between accounts | done |
| 43 | 1.27 | Windows and Docker networks: allow lists for Docker, an agent without administrator, service logs | done |
| 44 | 1.28 | Operations and supply chain: leadership transfer, signed releases, upgrades across protocols | done |
| 45 | 1.29 | Providers: honeypots without a pattern, deposits, the confidential tier's leftovers | planned |
| 18 | | Hub (Madang): provider discovery, latency probes, trust scores, cross-group CU ledger | on hold |
| 19 | | Buying CU with won through the hub (Toss Payments) | on hold |

## 20. Issues from real use: account policies and agent options without a terminal, task timings and names (1.4)

Done in 1.4.0 ([release notes](releases/v1.4.0.md)).

Why: the open GitHub issues, all filed while running the home cluster and
using it from a cloud sandbox over the HTTP API. They are small next to
the phases after this one, and phase 21 adds agent options that need #42
to be practical.

- **Agent options without reinstalling the service** ([#42](https://github.com/syang0531/pumasi/issues/42)).
  The service keeps its agent options in `agent.toml` in the state
  directory; `pumasi service status` prints them; `pumasi service set
  [ROLE] -- --allow-webgpu --no-allow-docker` changes only the given ones
  and restarts the service. Services installed by older releases are
  moved to the file on their first `service set`. The control plane and
  the dashboard services work the same way (`control-plane.toml`,
  `ui.toml`).
- **Account quotas and job policies from anywhere** ([#43](https://github.com/syang0531/pumasi/issues/43)).
  A documented `GET`/`PATCH /api/v1/accounts/{name}/policy` in
  `openapi.json`, where PATCH changes only the given fields and adds or
  removes list entries (`{"images": {"add": [...], "remove": [...]}}`); the
  CLI's `--add-images`/`--remove-images` (and the same for executors and
  tolerations) next to the replacing `--images`; an Accounts page on the
  dashboard where admins see and edit each account's quota and policy.
- **Submitters can read their own policy** ([#38](https://github.com/syang0531/pumasi/issues/38)):
  `whoami` includes it, `POST /api/v1/jobs?validate=1` runs the policy,
  quota and capacity checks without creating the job, and `capacity` in
  `/api/v1/status` counts only nodes that the caller's policy can use.
- **Task timings** ([#40](https://github.com/syang0531/pumasi/issues/40)):
  `queued_ms`, `fetch_ms`, `pull_ms` (0 when the image was cached),
  `run_ms` and `upload_ms` per task in the API, `pumasi job` and the
  dashboard, and the docs say which of them `wall_ms` and the receipt
  cover: `run_ms` only, for Docker as it already was for microVMs.
- **Node names in task views** ([#41](https://github.com/syang0531/pumasi/issues/41)):
  `node_name` next to `node` in the API, and names in `pumasi job`.

Gate: unit and end-to-end tests for `service set` on all three service
managers (CI's service job), the PATCH semantics and its OpenAPI schema,
`validate=1` answering 200 and 403 like a real submission, timings whose
`run_ms` is the task's `wall_ms` with the pull told apart, and a
Playwright test of the Accounts page; the curl
examples in docs/api.md run in CI. By hand: turn on WebGPU on every agent
with one `service set` each, and add an image to the cloud account's
policy from the dashboard through the tunnel.

## 21. Machines that sleep and machines without Docker (1.5)

Done in 1.5.0 ([release notes](releases/v1.5.0.md)). Two things differ
from the plan below: on Windows the blocker is a power request
(`PowerCreateRequest`), and the idle helper is started by the agent
service in the user's session and read through an anonymous pipe, not a
scheduled task with a named pipe
([why](architecture.md#idle-time-under-a-windows-service)).

Why: home machines sleep. When the iMac sleeps its node goes offline
after 10 seconds and its running tasks start again elsewhere from the
beginning; nothing can wake it when work is waiting for it. And old Macs,
or Windows PCs without Docker Desktop, cannot take Docker jobs even though
the same image would run in a microVM there.

- **Stay awake while working.** The agent holds the OS's sleep blocker
  while it runs tasks (IOKit power assertion on macOS,
  `SetThreadExecutionState` on Windows, a logind inhibitor on Linux) and
  lets go when it is idle, so the display still sleeps and the machine
  sleeps on its normal schedule afterwards. `--allow-sleep` opts out.
- **Say goodbye before sleeping.** The agent tells the control plane when
  the OS announces sleep (macOS sleep notifications, Windows
  `PBT_APMSUSPEND`, logind `PrepareForSleep`): its tasks are requeued at
  once instead of after the heartbeat timeout, the node shows as `asleep`
  rather than `offline`, and the node-offline alert skips it.
- **Wake-on-LAN.** Agents report their wired MAC addresses and LAN
  subnets. When queued work fits only sleeping nodes (or has waited longer
  than `--wake-after`), the control plane asks an online agent on the same
  subnet to send the magic packet. `pumasi node wake NODE` and a Wake
  button on the dashboard's node page do it by hand. Per node, opt-in
  (`--wake-on-lan`); the README says which macOS, Windows and BIOS settings
  it needs.
- **`executor = "image"`.** An image job that runs as Docker where the
  node has Docker and as a microVM where it does not (old Macs, Windows
  PCs without Docker Desktop). Jobs that need what only one of them offers
  (`gpus` through Docker, or the confidential tier) are placed
  accordingly; `pumasi job` shows which one each task used.
- **Idle detection under a Windows service.** A small helper started at
  sign-in (`pumasi idle-helper`, a scheduled task) reports the last input
  time to the service over a named pipe, so `--idle-minutes` works for the
  agent service too.
- **`--on-pause requeue`.** When a paused machine's owner comes back (on
  battery, input, outside the hours), stop its running tasks and run them
  elsewhere instead of finishing them (the default stays `finish`).
- A guide for putting Linux on a 2013-2014 Mac (Docker, KVM microVMs and
  WebGPU over Vulkan instead of macOS's limits).

Gate: unit and end-to-end tests with stand-in power and wake backends, the
magic packet's format, and an `image` job placed on a Docker node and on a
microVM-only node in CI. By hand: the iMac does not sleep during a
30-minute task and sleeps after it; a job selected to the sleeping iMac
wakes it from another machine on the LAN and runs; putting it to sleep
mid-task requeues the task within two seconds without an offline alert;
an `image` job runs as Docker on a Windows PC and as a microVM on the
iMac; a Windows agent service with `--idle-minutes 5` pauses while someone
types.

## 22. Monitoring: live microVM output, every GPU and temperature, node-to-node network (1.6)

Done in 1.6.0 ([release notes](releases/v1.6.0.md)). What differs from
the plan below: the guest streams its output over the console it already
has (Firecracker has no virtio console), as framed lines with an offset
and a checksum, and only the first MiB of each stream is live; per-node
thresholds and silences are set with the CLI, the API and the dashboard,
not in `cluster.toml` (`apply` keeps the cluster-wide rules), and the
dashboard edits silences but not yet the rules themselves (phase 23).
WebGPU adapters are the same GPUs, so they report through the vendor
paths ([details](architecture.md#phase-22-monitoring-everywhere-16)).

- **Live microVM output.** The guest streams stdout and stderr over a
  virtio console while the task runs (Firecracker, QEMU, WHPX and vz), so
  `pumasi logs -f` and the dashboard follow microVM tasks as they do
  Docker and wasm ones.
- **Temperatures on Windows** (WMI on its own thread: ACPI thermal zones,
  and LibreHardwareMonitor's sensors when it is running) and **GPU metrics
  for every vendor**: utilization and memory for Intel, AMD and Apple GPUs
  (IOAccelerator statistics on macOS, sysfs and DRM fdinfo on Linux, the
  GPU Engine performance counters on Windows), WebGPU adapters included.
- **The 10-second tier survives a control plane restart** (the last hour
  is written with the rest of the state).
- **Node-to-node latency and bandwidth.** Agents probe each other over
  iroh now and then (small, rate-limited); `pumasi net` and a dashboard
  matrix show it, and the file store picks the closest node cache.
- **Alerts:** silences, repeat and resolved notices, thresholds per node
  or label, and a test button for webhooks.

Gate: CI checks the live stream on Linux microVMs (KVM), the restart, the
probe matrix between local agents and silences. By hand: `logs -f` shows
a microVM task's output within a second on the iMac and a Windows PC;
Windows PCs show a temperature; the iMac's AMD GPU and an Intel GPU show
utilization.

## 23. Dashboard: change settings in the browser, sessions that survive restarts, canary rollouts (1.7)

Done in 1.7.0 ([release notes](releases/v1.7.0.md)). What differs from
the plan below: node labels and taints were already editable, so the
`cluster.toml` editor covers them with the alert rules; it refuses
schedules and `url_env` and never prunes (both would read files or the
environment on the dashboard's machine); per-node alert thresholds stay
in the CLI; and the Upgrade panel picks canaries only for a published
release (your own binaries take `pumasi upgrade rollout --canary`)
([details](architecture.md#phase-23-the-dashboard-changes-settings-17)).

- **Sessions kept in the control plane's state**, so restarting or
  upgrading `pumasi ui` (which 1.3's one-button upgrade does) no longer
  signs everyone out; a list of signed-in sessions with Revoke.
- **Edit in the browser** what is shown read-only now: alert rules,
  webhooks and silences, prices, cron schedules, node labels and taints, and each node's availability (slots,
  CPU cap, hours, AC power, idle minutes), written to the agent's
  `agent.toml` (phase 20) and applied without a manual restart. A `cluster.toml` editor shows the `apply` diff
  before applying it.
- **Canary rollouts:** `pumasi upgrade latest --canary NODE|SELECTOR`
  upgrades some nodes first and the rest after they have run tasks
  cleanly for a while; per-node selection in the Upgrade panel.
- **Streaming charts** (server-sent events) instead of 10-second
  snapshots, and a layout that works on a phone.

Gate: Playwright covers every new form, a `pumasi ui` restart that keeps
the sign-in, and a canary rollout between two local agents. By hand: the
owner changes an alert rule and a node's hours from a phone through the
tunnel, and upgrades the cluster with a canary.

## 24. File store on several machines and an S3-compatible gateway (1.8)

Done in 1.8.0 ([release notes](releases/v1.8.0.md)). What differs from
the plan below: a storage node is an owner node with the `storage` label,
whose value is its quota (`storage=200G`, or `yes` for 90% of its disk);
the gateway also offers CopyObject, DeleteObjects, ListObjects v1,
presigned URLs and streamed uploads, and each gateway write makes a
dataset version that replaces the gateway's previous one; damage in the
control plane's own store is reported, and repaired by restarting it
without its `blobs` directory
([details](architecture.md#phase-24-the-file-store-on-several-machines-18)).

Why: the store's only full copy lives on the control plane's machine; on
a single control plane a lost disk loses every dataset.

- **Replicas on owner nodes:** a replication factor per dataset (default
  2), placed on nodes labelled for storage within a disk quota each,
  repaired when a node is removed or stays offline, and scrubbed (hashes
  checked) now and then.
- **Writes acknowledged once they are on enough copies**, control plane
  replicas included, which closes the 30-second window after a failover;
  release binaries uploaded for a rollout are copied to the other control
  planes too.
- **S3-compatible gateway** in `pumasi ui` (`/s3`): GetObject, PutObject,
  HeadObject, ListObjectsV2, DeleteObject and multipart uploads, signed
  with SigV4 keys issued from access tickets, so `aws s3`, `rclone` and
  boto3 work against datasets.
- The dashboard's storage page shows versions, replicas and quotas.

Gate: CI deletes the control plane's blob directory and gets every dataset
back from node replicas, re-replicates after a node is removed, and runs
`aws s3 cp`, `rclone sync` and a multipart upload against the gateway. By
hand: a dataset survives moving the control plane to another PC without
copying `blobs`.

## 25. Scheduling: gangs, affinity, CPU and memory quotas, checkpoints (1.9)

Done in 1.9.0 ([release notes](releases/v1.9.0.md)). What differs from
the plan below: `spread` caps a group with `max` or only prefers the
emptiest without it; affinity names jobs of the same account by name or
id; a machine going to sleep gives checkpointing runs 10 seconds at most;
microVM tasks cannot checkpoint yet, and a WASM task is stopped at once
with what it saved so far (it cannot catch a signal); a checkpoint is
saved when a run is moved, not periodically
([details](architecture.md#phase-25-scheduling-19)).

- **Gang scheduling** (`gang = true`): all tasks of a job start together
  or none do.
- **Affinity and anti-affinity**: spread tasks over nodes or labels, run
  next to or away from another job's tasks.
- **Quotas in CPU and memory** (not only task counts), and quotas per
  node label.
- **Checkpoints:** preemption, drain, `--on-pause requeue` and sleep send
  the task a stop signal with a grace period; whatever it writes to its
  checkpoint directory goes to the store and comes back when the task runs
  again. An example resumes a long computation after being preempted.
- **Cron schedules in any time zone** (`tz = "Asia/Seoul"`).

Gate: end-to-end tests for each, including a checkpointed task moved off
a drained node that finishes without starting over.

## 26. GPUs: WebGPU timeouts and checks, AMD, shared GPUs (1.10)

Done in 1.10.0 ([release notes](releases/v1.10.0.md)). What differs from
the plan below: the timeout kills a worker process that holds the task's
device (dispatches are the bounded pieces, at most 16 queued), rather
than dropping the device inside the agent; AMD GPUs (and every other GPU
the CUDA benchmark cannot run on) are benchmarked and challenged over
WebGPU rather than with ROCm; parts of GPUs are Docker-only, in
hundredths of one GPU, share memory on trust, and can be turned off per
node (`gpu.share=off`); MIG slices are estimated, not benchmarked
([details](architecture.md#phase-26-gpus-110)).

- **WebGPU:** the job's timeout stops a runaway shader (work is split into
  bounded submissions and the device is dropped on timeout), a GPU
  challenge over WebGPU so untrusted adapters are billed at their real
  speed, and optional features (`shader-f16`, subgroups) where the
  adapter has them.
- **AMD:** a benchmark, the GPU challenge and Docker GPU jobs through
  `/dev/kfd` and `/dev/dri` (ROCm images).
- **Shared GPUs:** `gpus = 0.5` style fractions on time-sliced GPUs, and
  NVIDIA MIG slices scheduled as separate devices.

Gate: CI checks the timeout and the challenge on software rasterizers.
By hand: a never-ending shader stops at its timeout on the RTX 3080 and
the iMac; two half-GPU jobs share the RTX 3080; AMD Docker jobs only where
the owner has an AMD Linux machine.

## 27. Windows: Docker without Docker Desktop, ARM64 microVMs (1.11)

Done in 1.11.0 ([release notes](releases/v1.11.0.md)). The distro is
started at boot by a scheduled task that logs a hidden account on (WSL
does not run as the agent service's LocalSystem), and the agent starts
that task again when Docker stops answering. HCS was not adopted: the
cost is a second guest kernel and disk format, and CI cannot time it
against WHPX, so `scripts/windows/boot-times.ps1` measures it on real PCs
first. Signing still waits for SignPath Foundation.

- **Docker for machines nobody signs into:** `pumasi docker setup`
  installs dockerd in a small WSL distro that Pumasi manages, started by
  the agent service at boot, NVIDIA GPUs included through WSL's CUDA
  support; Docker Desktop stays supported.
- **MicroVMs on Windows on ARM** with QEMU (WHPX where QEMU supports it on
  ARM64, emulation otherwise).
- A measured look at Hyper-V's compute service (HCS) as a faster backend
  than QEMU with WHPX, adopted only if it is clearly faster.
- Windows binaries signed once SignPath Foundation approves the project
  (the workflow is ready; [signing.md](signing.md)).

Gate: CI installs the WSL distro on a Windows runner (or checks the steps
up to what nested virtualization allows). By hand: a fresh Windows PC
without Docker Desktop runs Docker and GPU jobs as a service after a
reboot, before anyone signs in.

## 28. Operations: limits, audit log pruning, SCIM, the CLI behind an HTTPS proxy (1.12)

Done in 1.12.0 ([release notes](releases/v1.12.0.md),
[details](architecture.md#phase-28-operations-112)). Shared limits apply
to dashboards run with the admin ticket and live in the leader's memory
(a failover resets them). Keycloak has no SCIM client of its own, so CI
sends the requests Entra ID and Okta send, and the Keycloak end-to-end
test plays the directory with curl for a user signed in through
Keycloak. Followers answer the dashboard's status, events and current
metrics for admins and viewers; the API and the CLI still read from the
leader. Proxy settings apply to agents and control planes too
(`PUMASI_PROXY=off` opts out).

- Per-peer limits on unauthenticated sign-in calls at the control plane,
  and request limits and failed sign-in counts shared by every `pumasi ui`
  process (kept in the control plane).
- **Audit log pruning** behind a signed checkpoint, so `audit verify`
  still proves nothing before the checkpoint changed.
- **SCIM provisioning** (Entra ID, Okta, Keycloak): people removed in the
  identity provider lose their sessions at once.
- **The CLI behind an HTTPS proxy** (`HTTPS_PROXY` with CONNECT and an
  extra CA for the relay), for clients such as cloud sandboxes that only
  have a proxy; the HTTP API stays the way for clients that keep keys in
  headers.
- Followers answer reads (status, events, metrics), so a busy leader does
  less.

Gate: CI tests the limits across two `pumasi ui` processes, a pruned log
that still verifies, SCIM against Keycloak, and the CLI through a local
CONNECT proxy.

## 29. Upgrades that reach the control plane, and the flaky checks (1.13)

Done in 1.13.0 ([release notes](releases/v1.13.0.md),
[details](architecture.md#phase-29-upgrades-that-reach-the-control-plane-113)).
What differs from the plan: openraft 0.9 has no leadership transfer, so
the leader steps down by restarting last, once every other replica runs
the new version, and the others elect a new leader (one that comes back
within the election timeout may win again, already upgraded). Replicas
before 1.13 cannot take part, so a cluster with replicas goes to 1.13 by
hand once. A dashboard alone on its machine installs the rollout's binary
itself; one sharing the binary follows it, down too after a rollback.
CI's "previous release" is the latest published one (1.11.0 when this
was written, which installs and restarts without a trial) plus a build of
this commit for the trial and rollback. The three flaky tests each had a
real cause (the purge point read back with the wrong type, a failed start
keeping its databases open, the agent cache's garbage collection removing
a download in progress, and control plane stalls counted against nodes'
heartbeats). The Intel Mac flake is not explained: CI now records what
the client sees when it happens.

Why: every release since 1.3 says "upgrade the control plane first (stop
it, replace the binary, start it)", by hand on its machine, and on three
replicas that is three machines. Two CI flakes have been rerun since phase
20 without a cause, and a third (a restarted replica that cannot read its
own log) showed up while this roadmap was written; one of them (the local control plane answering only
after a minute on the Intel Mac runner) may be a real slowness on old
Macs.

- **The control plane upgrades itself.** `pumasi upgrade latest` and
  `upgrade rollout` (and the dashboard's Upgrade button) upgrade the
  control plane after the agents, through its service manager, with the
  same signed-binary check and a rollback when the new binary does not
  come back healthy within a timeout. With replicas: followers one at a
  time, then a leadership transfer, then the old leader, never losing the
  quorum; `pumasi upgrade status` shows each replica's version.
- **The dashboard service** (`service install ui`) is upgraded with its
  control plane, so the cluster ends up on one version without a terminal.
- **The Intel Mac flake:** find why `pumasi status` fails for 1 to 2
  minutes after the service starts on `macos-15-intel` (the service logs
  `control plane started` within a second), and fix the cause rather than
  the wait.
- **The Windows heartbeat flake** in `manage::selectors_drain_and_preemption`
  (two agents missing heartbeats 5 seconds apart): find whether the test
  or the agent is at fault; a real agent should not miss a heartbeat while
  idle.
- **The HA restart failure** seen on this roadmap's own pull request
  (#60, `ubuntu-latest`, `three_replicas_survive_losing_the_leader`):
  the crashed leader would not start again because openraft asked for a
  log entry at index 31975955732986110, far past anything written, and
  every retry after that failed with the file store's database still
  locked by the failed start. Find where the bogus index comes from (the
  log, the committed or purged id, or the applied id in `state.redb`)
  and release everything a failed `Cluster::start` opened.
- The long checks also soak on Windows (today Linux and macOS only).

Gate: CI upgrades a service-installed control plane from the previous
release on Linux, macOS and Windows, rolls a three-replica cluster to a
new binary without failing a running job, and rolls back a binary that
exits at start; the three flaky tests pass 50 runs in a row on their
runners.
By hand: the owner upgrades the home cluster, control plane included, from
the dashboard through the tunnel.

## 30. Old Intel Macs: faster microVMs, microVM checkpoints, Mac sensors (1.14)

Done in 1.14.0 ([release notes](releases/v1.14.0.md),
[details](architecture.md#phase-30-old-intel-macs-114)).
What differs from the plan: unpacked image disks were already kept by
digest since phase 3, so the gain is the warm guest, which skips the VMM
start, the kernel boot and the mounts. The pool keeps at most one spare
guest per image, CPU count and memory size, two in all by default
(`--warm-vms`), within a quarter of the machine's memory rather than the
node's slots (a waiting guest runs nothing, and a task that takes it uses
its slot as before); tasks with a network card or GPUs boot cold. A
microVM's checkpoint crosses the VM's existing input and output disks as
`checkpoint/` entries rather than a disk of its own, so the agent stores
it exactly like a Docker task's. The Mac's CPU package power is read
(`pumasi sensors`) but not sent to the control plane yet, since that
needs a new metrics field. Release builds of `x86_64-apple-darwin` were
already made on Apple Silicon; CI now also builds it there, checks its
minimum OS, and runs the Intel tests under Rosetta 2. The recorded SMC and
IOReport fixtures are written in the formats `smc -l` and IOReport print
on a 2014 iMac, a 2017 MacBook Pro and an M1, not captured from the
owner's iMac; `pumasi sensors --raw` prints the same format, so a real
dump can replace them. Warm guests under Virtualization.framework and
WHPX are not checked in CI (no runner can boot them): a guest that does
not see its task within 15 seconds falls back to a cold boot and turns
the pool off on that node with a warning.

Why: the 2014 iMac takes image jobs only as microVMs (no Docker on its
macOS), and every task pays a full boot and image unpack; microVM tasks
cannot checkpoint, so when it sleeps or its owner comes back they start
over elsewhere; and Macs report no temperature or GPU power, so the
temperature alert never fires for them. GitHub's Intel Mac runner
(`macos-15-intel`) is announced until autumn 2027.

- **Warm microVMs:** keep a small pool of booted, idle guests per image
  (bounded by memory and the node's slots, off on battery) and hand a task
  to one; reuse unpacked image disks between tasks of the same digest.
  On every backend, not only vz.
- **MicroVM checkpoints:** the guest gets the same stop signal and grace
  period as Docker tasks, and its checkpoint directory is a disk the agent
  stores like a Docker task's (phase 25), so a microVM task moved by sleep,
  drain or `--on-pause requeue` resumes.
- **Mac sensors:** CPU and GPU temperatures and package power through the
  SMC on Intel Macs and the IOReport/HID sensors on Apple Silicon, in
  `top`, the dashboard and the temperature alert.
- **After the Intel runner:** build `x86_64-apple-darwin` on an Apple
  Silicon runner, keep the minimum-OS check on the binary, and run the
  Intel tests under Rosetta 2 where they can; the README says what is then
  checked on real Intel Macs only.

Gate: CI times a second microVM task of the same image on Linux (KVM)
against the first and expects it well under half; a checkpointed microVM
task moved off a drained node finishes without starting over; sensor
parsing is tested against recorded SMC and IOReport output. By hand: on
the iMac, the second `vm run` of an image starts in seconds, a microVM
task resumes after the iMac sleeps, and the dashboard shows its CPU
temperature.

## 31. Monitoring and the dashboard: what 1.6 and 1.7 left in the CLI (1.15)

Done in 1.15.0 ([release notes](releases/v1.15.0.md),
[details](architecture.md#phase-31-monitoring-and-the-dashboard-115)).
What differs from the plan: postcard keeps existing messages as they are,
so the new data travels in new calls rather than new fields: the alert
tuning and silences of a `cluster.toml` go in `ApplyMore`, each event's
message key in `EventsKeyed`, the firing alerts' keys in `AlertTexts`, and
the extra sensor readings in a `MetricsExtra` message beside each sample
(which also carries the Mac's and RAPL's CPU package power to the
dashboard, left over from phase 30). Pushed charts are a long poll
(`MetricsWait`) that the control plane answers when the node's next sample
arrives, not a new stream; the dashboard's server-sent events follow it,
and fall back to the 2-second poll against an older control plane. A
silence in the file gets its id from its name, so `apply` finds it again,
and only `apply --prune` removes one the file no longer lists (the
dashboard never prunes); the editor shows the thresholds and schedules
(without their jobs, which `apply` then keeps) but not the silences, whose
names the control plane does not keep. The guest had no ring buffer: it
stopped printing after 1 MiB, and now a separate thread reads the output
files behind the task and streams up to the 4 MiB the result keeps. The
serial console of Firecracker and QEMU turned out too slow for that (a
few KiB a second, with the vCPU held up while it prints), so on those
backends the output goes to a region at the end of the output disk that
the agent reads from the disk file; vz keeps its virtio console. Windows reports a GPU's temperature
(from `D3DKMTQueryAdapterInfo`, WDDM 2.4 drivers) but not its power, which
the driver gives only as a share of a limit it does not name. Intel's
integrated GPUs have no sensors of their own and report the CPU package's
temperature and RAPL's `uncore` power. RAPL counters are readable by root
only on most distributions, so an agent running as another user reports no
CPU power on Linux. Per-node thresholds name nodes by the `name` label,
which cannot hold spaces. The by-hand checks (a phone, a Linux machine with
an Intel or AMD GPU) are in the phase's QA list.

Why: phases 22 and 23 left several things CLI-only or partial, and the
Korean dashboard still shows events in English.

- **Everything in `cluster.toml` and the browser:** per-node and
  per-label alert thresholds and silences in `cluster.toml` (`apply` and
  its diff), and the dashboard's editor takes schedules too; secrets are
  listed, added and rotated from the dashboard (values never shown again).
- **Charts pushed by the control plane** over the stream instead of
  polled every 2 seconds behind it.
- **Live microVM output past the first MiB** (the guest's ring buffer
  is drained continuously instead of stopping).
- **GPU temperature and power for Intel and AMD on Linux** (hwmon) and
  on Windows where the driver exposes them; Macs come in phase 30.
- **The network to the file store:** agents measure latency and
  throughput to the control plane's store, not only to each other, and
  the matrix shows it.
- **Events and alert notices in Korean** on the Korean dashboard (a
  message key and arguments with each event instead of English text).

Gate: Playwright covers the new forms and a chart that moves without a
poll; CI checks a 5 MiB live microVM stream on Linux and an `apply` of
per-node thresholds. By hand: the owner silences one node and edits a
schedule from a phone; a Linux machine with an Intel or AMD GPU shows its
temperature.

## 32. GPUs: enforced memory for parts of GPUs, drawing over WebGPU, several adapters (1.16)

Done in 1.16.0 ([release notes](releases/v1.16.0.md),
[details](architecture.md#phase-32-gpus-116)). What differs from the
plan: MPS limits come from the client side
(`CUDA_MPS_PINNED_DEVICE_MEM_LIMIT` and
`CUDA_MPS_ACTIVE_THREAD_PERCENTAGE` in the container, with the daemon's
pipe directory mounted), which stops accidents rather than a hostile task;
MPS runs only on Linux, with the agent as root, Docker, a Volta or newer
GPU and containers that run as root. Windows and WSL have no MPS, so the
RTX 3080's PC keeps time slicing, and the by-hand check of two half-GPU
jobs moves to a Linux machine with an NVIDIA GPU (on the 3080 it checks
that the GPU says "time-sliced, memory on trust"). MIG slices are measured
and answer the GPU check in a child process each (`pumasi __cuda-slice`),
because CUDA shows a process only the slice named in its environment
before it starts. Drawing takes WebGPU's descriptors as JSON with
WebGPU's names rather than one import per field, and `dispatch_groups`
binds several groups for compute. Several adapters come from one node,
are chosen with `select`, and split the job's GPU memory evenly; only
1.16 agents get such tasks. Components run with WASI preview 2 but without
a GPU: Wasmtime does not run `wasi:webgpu` yet (wasi-gfx's runtime pins
its own Wasmtime and wgpu), so WebGPU tasks stay core modules.

Why: parts of GPUs (`gpus = 0.5`) share memory on trust, so one task can
take all of the RTX 3080's memory from the other; WebGPU offers compute
shaders only, so the iMac's and other CUDA-less GPUs cannot draw; and a
WebGPU task gets one adapter.

- **Memory limits for parts of NVIDIA GPUs** with the CUDA MPS server
  (`CUDA_MPS_PINNED_DEVICE_MEM_LIMIT` and an active-thread percentage per
  task), started by the agent where the driver allows it; time slicing
  without limits stays the fallback and is shown as such.
- **MIG slices benchmarked** like whole GPUs instead of estimated.
- **WebGPU textures, samplers and render passes** (and more than one bind
  group), with a rendering example checked against the CPU.
- **Several adapters per task** (`gpus = 2` on wasm jobs) where the node
  has them.
- **WASI preview 2 components** for wasm jobs, and `wasi:webgpu` once
  Wasmtime runs it, next to today's core modules.

Gate: CI runs the drawing example on software rasterizers on Linux,
Windows and macOS, and a component job everywhere; the MPS limit is tested
against a stand-in. By hand: two half-GPU jobs on the RTX 3080, where the
one that asks for more than its half fails with an out-of-memory error
and the other keeps running; the drawing example on the iMac's AMD GPU.

## 33. Windows: HCS if it is faster, signed binaries, a cleaner WSL Docker (1.17)

Done in 1.17.0 ([release notes](releases/v1.17.0.md),
[details](architecture.md#phase-33-windows-117)). What differs from the
plan: the two items that waited on the outside did not move. No
`boot-times.ps1` numbers have come from real PCs, so there is no HCS
backend and nothing to drop yet; it is decided when the numbers come, in
a release of its own. SignPath has not approved the project, so releases
stay unsigned and the `sign` job stays ready. `docker remove` finishes in
one go by running a one-shot task as the hidden account that unregisters
the distro and shuts its WSL VM down (only the account itself can), and
`docker setup` repairs the account's flags and group, the task, and the
distro's `wsl.conf` and start script. CPU temperatures without
LibreHardwareMonitor come from HWiNFO's shared memory and Open Hardware
Monitor, plus the thermal zone counters for agents without administrator
rights; "Distance to TjMax" sensors no longer count as temperatures. The
phase also took 1.15's leftover: the dashboard's `cluster.toml` editor
shows the file's silences, the name kept in the silence's `by` field so
neither the storage layout nor the protocol changes.

Why: phase 27 left HCS waiting for `scripts/windows/boot-times.ps1` on
real PCs, signing waiting for SignPath Foundation, and `docker remove`
leaving the hidden account's profile until a reboot. This phase comes
after the measurement and the approval have had time to arrive.

- **HCS backend, only if the measurement says so:** when
  `boot-times.ps1` shows HCS booting clearly faster than QEMU with WHPX
  on the owner's PCs, add it as a microVM backend (its own guest kernel
  build and VHD), picked automatically where it works; otherwise record
  the numbers and drop it from the roadmap.
- **Signed Windows binaries** once SignPath approves (the workflow's
  `sign` job is ready); Smart App Control then stops blocking installs and
  upgrades.
- **`pumasi docker remove` finishes in one go** (stop the WSL VM, then
  remove the profile), and `docker setup` repairs a distro whose task or
  account was changed by hand.
- Windows desktops without LibreHardwareMonitor: a documented, opt-in
  way to get CPU temperatures (no kernel driver ships with Pumasi).

Gate: CI runs the HCS backend's microVM tests where the runner allows it
(or its unit tests and a recorded boot otherwise), and `docker remove`
then `setup` on a Windows runner. By hand: `boot-times.ps1` numbers in the
release notes; a signed binary installs with Smart App Control on.

## 34. File store and microVM networks: node caches, images from the store, UDP and allow lists (1.18)

Done in 1.18.0 ([release notes](releases/v1.18.0.md),
[details](architecture.md#phase-34-file-store-and-microvm-networks-118)).
What differs from the plan: allow lists and caps are for microVMs only;
Docker's network stays all or nothing, so a Docker job with a list is
refused and an `executor = "image"` job with one runs as a microVM. The
cache quotas are node labels (`cache=SIZE` replaces `--store-cache`,
`cache.account=SIZE` is each account's share) rather than a new kind of
setting. Images come from the store after the first pull, but a tag
reference asks the registry for its manifest again after ten minutes, so
a re-pushed tag is noticed (a digest reference never asks). IPv6 is a
private prefix behind the gateway that forwards to the host's IPv6; the
guest prefers IPv4. Firecracker uses TAP devices only when QEMU is not
installed and the agent runs as root. Egress is billed both ways at the
egress rate, from a figure the node signs and the control plane bounds by
the cap and the billed time. Schedules cannot carry allow lists yet (their
record has no room for them), so they refuse such jobs. The iMac check is
by hand, as planned.

Why: node caches have only a size cap, private images are pulled from the
registry again for each job, and microVM networks forward TCP and DNS
only, with no per-job allow list and no billing for egress.

- **Node cache quotas** per node (like the storage label's quota) and
  per account, with eviction that keeps what queued jobs need.
- **Images through the store:** a private image's layers are pulled once
  into the store and nodes fetch them from the closest copy, for Docker
  and microVMs, so the registry is not asked again for each job.
- **MicroVM networks:** UDP (and so QUIC), IPv6 where the host has it,
  per-job egress allow lists (`network = ["pypi.org:443", ...]`) and
  bandwidth caps, with the same private-range blocking as today; egress
  counted per task and billed in CU at the price list's rate.
- Firecracker without QEMU gets a network where the agent may create TAP
  devices (as root on Linux).

Gate: CI pulls a private image once for a 4-task job over two nodes, runs
UDP and an allow list in Linux microVMs (a denied host fails, an allowed
one answers, a private address stays blocked) and checks the egress
figure on the receipt. By hand: a microVM job on the iMac reaches only
its allow list.

## 35. High availability and the remote API: reads from followers, limits that survive a failover, ACME (1.19)

Done in 1.19.0 ([release notes](releases/v1.19.0.md),
[details](architecture.md#phase-35-high-availability-and-the-remote-api-119)).
What differs from the plan: the limits are not replicated as they
change but written down as one compacted record every 2 seconds when
they changed (2,000 entries of each kind at most, blocks and the
emptiest buckets first), so a crash can lose up to the last 2 seconds of
counts; a new leader keeps the stricter of that record and what it
counted itself. Followers answer jobs from the copy the leader sends
them: jobs queued or running, and those that ended in the last ten
minutes while this leader watched (20,000 tasks at most); older jobs and
task output still come from the leader, and metrics history comes from
the follower's own store only while it is in step. A submitter's status
needs its account's capacity in that copy (accounts with live submitter
tickets, 64 at most). A replica counts as moved when its new address
shares no direct address and no relay with the stored one; it says so at
start (every second for 30 seconds) and every 30 seconds after, and may
start one election before the leader has the new address. `?wait=` and
`logs -f` wake on any task write or new output, coalesced over 5 ms; a
1.18 control plane is polled as before. Caps per job bind every job of
the account whoever submits it, like quotas (the job policy binds only
submitter tickets); at the CU cap the tasks that have not run fail and
the running ones finish, so a job can go over by what was running, and
`apply --prune` leaves caps alone. ACME orders one certificate for all
`--acme` names with the challenge picked up front (TLS-ALPN-01 on the
dashboard's port by default, HTTP-01 on a listener of its own that also
sends browsers to HTTPS); no DNS-01, so no wildcards, and no external
account binding. The Pebble check runs on Linux CI only.

Why: phase 28 left the API and the CLI reading from the leader, shared
limits in the leader's memory, and replicas that must be removed and
invited again when they move; the remote API still needs certbot, a proxy
or a tunnel for its certificate, and `?wait=` polls.

- **The API and the CLI read from followers** (status, jobs, events,
  metrics history) with the same freshness rule as the dashboard;
  submitters too, for their own jobs.
- **Shared limits and sign-in blocks replicated** (compacted, not one
  log entry per request), so a failover keeps them.
- **Replicas that move** update their address in the membership
  themselves, signed by their key.
- **`?wait=` and `logs -f` pushed** by the control plane instead of
  polled.
- **Policies per job:** an account policy can cap CPUs, memory and CU per
  job, not only per account.
- **ACME** in `pumasi ui` (`--acme DOMAIN`, HTTP-01 and TLS-ALPN-01) for
  machines that face the internet without a proxy.

Gate: CI kills the leader during a burst of failed sign-ins and the limit
holds on the new leader; a replica restarted on another address rejoins
without an invite; ACME against a local Pebble server; `?wait=` answers
within 100 ms of a job finishing. By hand: the cloud sessions keep working
through the tunnel while the owner restarts the leader.

## 36. Result checks: honeypot tasks, disk and memory challenges, re-benchmarks (1.20)

Done in 1.20.0 ([release notes](releases/v1.20.0.md),
[details](architecture.md#phase-36-result-checks-120)).
What differs from the plan: a honeypot is sent right after a task ends,
one at a time per node, with the chance of the node's trust level (new
providers 10%, other providers 2%, after a strike 25%, trusted nodes and
the owner's none); it copies the job name, limits (no fuel cap, a
timeout of at least 2 minutes), executor and tolerations of that task.
Built-in honeypots are seeded integer loops (a wasm module, or `sh` on
one image for Docker and microVMs, `busybox:1.36` by default) and use no
GPU, so GPU results are checked only by account honeypots; an account's
own honeypots (`pumasi honeypot add`) go only after that account's tasks
and only once a trusted machine has run them again with the same answer,
and cannot use the file store, a network allow list, checkpoints, gangs
or the confidential tier. A wrong answer forfeits that run and strikes
the node like a check mismatch (so its re-run rate goes to 100% as
before), and holds every earning of the node's account for a day
(`--hold`), not only that provider's receipts; `pumasi honeypot release`
ends it early. Honeypots are billed like any run (built-ins to the
owner) so the provider cannot tell them by their pay, and are hidden from
job lists, events and the account's own view. They hide the work, not
the moment: a provider that watches for a short task right after each
real one could guess. The disk challenge (write seeded data with direct
I/O, read it in an order the cluster picks, follow dependent 4 KiB reads,
256 MiB at most) and the memory challenge run on providers that speak
agent minor 11 and have a disk that takes direct I/O; they prove the work
was done at that speed, not that the data was on the disk, so an agent
modified to keep it in memory passes. The agent's own memory and disk
benchmarks now use the challenge's code (benchmark version 2) so that an
honest node measures what the cluster times. Every figure is timed again
every 24 hours (`--retime`); a drop past the existing benchmark-drop
threshold raises that alert, and a timeout is recorded without a strike.
Until a 1.19 provider is upgraded and timed it has no `disk` label.
The score is (uptime + 2 x checks + finished runs) / 4 out of 1000,
uptime with a 7-day half-life and the rest over the node's whole life
(announced sleep does not count as downtime); placement compares it in
steps of 100 after spread groups and own machines, before free slots.
Counts behind the score are written every 5 minutes, so a failover can
lose up to 5 minutes of them. Honeypots are managed in the CLI only; the
dashboard shows scores and timings.

Why: the research's answer for work that is not deterministic (Docker,
microVMs, GPUs) is tasks with known answers, and it is still open: the CPU
and GPU challenges keep billed speed honest, not results, and disk and
memory figures are taken on trust. This matters once outside providers
are invited, which is why it comes last.

- **Honeypot tasks:** the control plane slips tasks with known answers
  (built-in ones per executor, and an account's own via `pumasi honeypot
  add`) into providers' queues at a rate set per trust level; a wrong
  answer holds that provider's receipts, lowers its score and raises its
  re-run rate, like a check mismatch today. Providers cannot tell them
  from real tasks by their image, size or timing.
- **Disk and memory challenges** next to the CPU one, and **periodic
  re-benchmarks** (not only at join), with a drop raising the existing
  benchmark alert.
- **A score per provider** (uptime, check and honeypot results,
  completed tasks) in `pumasi node`, the dashboard and placement, the
  in-cluster half of the hub's trust score.
- **Labels from checked figures:** the automatic `disk=nvme|ssd|hdd`
  label follows the disk challenge, so a node that claims NVMe and
  measures like an HDD loses it, and selectors can trust it.

Gate: CI runs a provider that returns wrong answers to a honeypot and
gets its receipts held, one that inflates its disk benchmark and gets
caught, and placement that prefers the higher score. By hand: an invited
provider's score in the dashboard after a day of work.

## 37. Cluster management: retries, reruns, suspended jobs, periodic checkpoints, what tasks really use (1.21)

Done in 1.21.0 ([release notes](releases/v1.21.0.md),
[details](architecture.md#phase-37-cluster-management-121)).
What differs from the plan: `retry_on` also takes `error` (the node could
not run the task, e.g. its image would not pull), and leaving it out
means `exit`, `oom`, `timeout` and `error`; `exit` covers WASM traps too.
A task learns which retry it is from `PUMASI_RETRY` (0 on the first
run). The delay starts at `retry_delay` (10 s by default) and doubles up
to an hour; retries do not count against `max_attempts`, and a retry
goes to a node where the task has not just failed when one can take it,
else to the same one. OOM is told from the run's outcome (Docker's OOM
kill, the WASM engine's memory limit). Gangs refuse retries for
now (a lost gang member already restarts the gang). Reruns take
`--failed` (failed and cancelled tasks) or any finished task by
`--task`, also while the rest of the job runs; a rerun task loses its
output and checkpoint, starts its retries over, and its earlier attempts
no longer count against `max_attempts`; a job whose inputs were already
collected from the file store (long after it finished) cannot be rerun
from them. A suspended job has no state of its own (older clients would
not decode it): `pumasi job`, the API's `waiting` and the dashboard say
it is suspended; its running tasks move like a drain (a checkpoint first
where the job keeps them, else cancelled) and its queue timeout stops
until it resumes. Periodic checkpoints are asked for with a request file,
`/checkpoint/.pumasi-checkpoint`, not a signal: SIGTERM already means
stop, and other signals kill programs that do not catch them. The task
saves, then deletes the file within its grace period, and the agent
stores what `/checkpoint` then holds; a task that does not answer is
asked again next period. They are Docker's and WASM's: microVM jobs
refuse `checkpoint_every` (an image job with it runs as Docker), and
agents older than 1.21 are not given such runs. Usage comes from the
container's cgroup on Linux (v2, or v1) every half second, from `docker
stats` every 2 seconds elsewhere (so short peaks can be missed), from the
VMM process (read with sysinfo on every OS, so no Job Objects; it
includes the VMM's own memory) and the gateway's counts for microVMs,
and from the engine (peak linear memory, the CPU time of its thread) for
WASM. The hint says when a task used under a quarter of the memory it
asked for (256 MiB or more) or of its CPUs (one or more, over at least
10 s). Schedules carry allow lists, caps, parts of GPUs, retries and
`checkpoint_every` in a new record beside the schedule
(`SetScheduleMore`, `ApplySched`). The control plane keeps the last 50
attempts of a task.

Why: a task that exits non-zero, runs out of memory or times out fails
its job at once (`max_attempts` covers lost nodes only), and the only
way to run its failed tasks again is a new job; a checkpoint is saved
when a run moves, so a PC that loses power or crashes loses everything
since the last move; there is no way to hold a job without cancelling
it; and nobody can see what a task really used, only what it asked for
(CPU quotas count the CPUs asked for). Schedules still refuse allow
lists (phase 34).

- **Retries on failure:** `retries = N` in the job file, with
  `retry_on` (`exit`, `oom`, `timeout`; exit codes such as `exit:75`)
  and a delay that doubles from `retry_delay`; a retry prefers another
  node. `pumasi job` and the dashboard show every attempt and why it
  ended, and each attempt is billed as a run, as today.
- **Reruns:** `pumasi job rerun JOB [--failed | --task N...]` runs the
  given tasks again under the same job id (new attempts, same inputs),
  so a job with three failed shards of a hundred does not start over.
- **Suspended jobs:** `pumasi job suspend|resume JOB` (and the API):
  queued tasks wait, running ones save a checkpoint where they can and go
  back to the queue; a suspended job's tasks do not count against quotas.
- **Periodic checkpoints:** `checkpoint_every = "15m"` asks Docker and
  microVM tasks for a checkpoint on that period (the same signal and
  `/checkpoint` directory as phase 25), and the agent stores each one, so
  a machine that dies without notice loses at most the period. WASM tasks
  get the request as a file they can look for (WASI has no signals).
- **What tasks use:** each run's CPU time, peak memory, disk and network
  bytes, from cgroups on Linux (Docker, and the VMM process of microVMs),
  Job Objects on Windows and the engine for WASM, in `pumasi job`,
  `describe job`, the API and the dashboard; `pumasi job` points out
  tasks that asked for far more than they used.
- **Schedules carry allow lists and bandwidth caps** in the schedule
  extension record (`SetScheduleExt`), so they no longer refuse them.

Gate: CI runs a task that fails twice and then succeeds with
`retries = 2`, reruns only the failed tasks of a job, kills an agent
(no goodbye) running a Docker task that checkpoints every 10 seconds and
sees it resume elsewhere from the last checkpoint, checks the peak
memory of a task that allocates a known amount within 10%, and runs a
schedule with an allow list. By hand: a long job on the home cluster
survives pulling a PC's power plug.

## 38. Monitoring: energy per task, electricity against earnings, pausing when hot, more alert channels (1.22)

Done in 1.22.0 ([release notes](releases/v1.22.0.md),
[details](architecture.md#phase-38-monitoring-122)).
What differs from the plan: watt-hours appear with each attempt in
`pumasi job`, the dashboard and the API's runs, not in receipts: signed
receipts stay as they were, so older clients and `verify-receipts` read
them unchanged. GPU power is shared equally among the runs holding the
GPU, and a WASM run, whose CPU time the agent does not sample while it
runs, counts as one busy core. The daily view prices each node's hours
at its price as it is now (a price set today also prices last week), and
counts the CU its runs were worth at the cluster's rates even for the
owner's own runs, which move no CU, next to what other accounts paid.
The electricity price, cheap hours and temperature limit are kept by the
control plane (`node set` changes them without restarting the agent),
and `pumasi energy` is the new command for the daily view. Cheap hours
are whole hours of the control plane's time zone (`23-07@80`). The
temperature pause is not stored: a control plane that restarts lets the
node work until it is over its limit for another minute. `bench
--estimate` takes CU rates from the cluster when a ticket is at hand
(else the defaults) and power from the CPU package while the benchmark
runs, which leaves out the GPUs and the rest of the machine, so
`--watts` takes a power meter's figure. On Linux, `service install` of a
system agent (which runs as root and reads RAPL anyway) writes the udev
rule for other users; `service rapl --add-user USER` does it for an
agent run as a user. ntfy servers other than ntfy.sh and `ntfy.*` hosts
take `--format ntfy`; email goes through `smtp://` (STARTTLS required
except to a server on the same machine) or `smtps://`. `--keep-metrics`
is off by default.

Why: since 1.15 the cluster reads CPU package and GPU power on most
machines but only charts it. The research asked to show providers what
they would earn against what their electricity costs before they join;
old iMacs and laptops run hot under load with nothing to stop them but
the alert; Linux reports CPU power only to agents running as root; and
alerts reach Slack, Discord or a JSON webhook only.

- **Energy per run:** the agent integrates CPU package power (RAPL, the
  SMC and IOReport, Windows where a monitor gives it) and GPU power over
  each run, sharing the CPU's among the node's runs by their CPU time;
  watt-hours in `pumasi job`, the dashboard and the receipts (shown, not
  billed).
- **Electricity against earnings:** an electricity price per node
  (won per kWh, with optional cheaper hours) in `node set` and
  `cluster.toml`, and a view per node and account of CU earned against
  electricity spent per day. `pumasi bench --estimate [--price 120]`
  prints, before joining, the CU per hour this machine would earn at the
  cluster's prices and the power it would cost.
- **Pausing when hot:** `node set --max-temperature 85` stops new tasks
  while a CPU or GPU stays over the limit for a minute, and with
  `--on-pause requeue` moves the running ones, like the other
  availability rules.
- **CPU power without root on Linux:** `service install` (run as root)
  makes the RAPL energy counters readable to the agent's group with a
  udev rule, documented for agents installed otherwise.
- **More alert channels:** Telegram, ntfy and email (SMTP with STARTTLS)
  next to Slack, Discord and JSON, with `webhook test` for each.
- **Longer history:** `--keep-metrics 90d` keeps hourly averages past
  the 7 days of today, for energy and score trends.

Gate: CI integrates a recorded power trace into the expected watt-hours,
sends a test alert to Telegram and ntfy stand-ins and a local SMTP
server, keeps tasks off a node whose recorded temperature is over its
limit, and checks the udev rule `service install --dry-run` writes. By
hand: the owner sets the electricity price, sees the RTX 3080 PC's
earnings against its power for a day, and gets an alert on the phone
through ntfy or Telegram.

## 39. Dashboard: what is still CLI-only, and alerts pushed to the phone (1.23)

Why: honeypots and holds (1.20) are CLI-only, the `cluster.toml` editor
takes no job files or `url_env` and never prunes, canary rollouts of
your own binaries need the CLI, phases 37 and 38 add job actions and
figures the browser should show, and alerts reach a phone only through a
chat service.

- **Result checks in the browser:** honeypots listed, added from a
  finished job and removed, the verify policy edited, holds released;
  each node's score over time.
- **Job actions and figures:** retries in the submit form, rerun of
  failed tasks, suspend and resume, and each task's use and energy
  (phases 37 and 38).
- **The `cluster.toml` editor** takes schedules' job files (uploaded with
  the file) and `url_env`, and offers prune with a diff that lists what
  would be removed.
- **Your own binaries** uploaded for a rollout or a canary from the
  Upgrade panel, like `upgrade rollout`.
- **Alerts pushed to the phone:** the dashboard installs as a phone app
  (a web app manifest and a service worker) and alerts arrive as Web Push
  notices (VAPID keys kept by the control plane), also through the
  tunnel, with no chat service needed.

Gate: Playwright adds and removes a honeypot, releases a hold, reruns
failed tasks, prunes from the editor after its diff, uploads a binary
for a canary, and receives a test alert through a push subscription in
Chromium. By hand: the owner's phone shows a push notice when a node
goes offline.

Done in 1.23.0 ([release notes](releases/v1.23.0.md),
[details](architecture.md#phase-39-dashboard-123)).
What differs from the plan: result checks have their own page, Checks,
next to Nodes; a honeypot is made from a finished job's succeeded tasks
(up to 16) with a button on the job's page, and the score over time is
recorded by the control plane once an hour for each node and kept 400
days, also in `pumasi score --days N` and `GET /api/v1/scores`. Rerun,
suspend and resume and each task's use and energy were already on the
job page (1.21, 1.22); the submit form adds retries and "retry on",
which override the job file's. A push subscription is a webhook of the
new format `webpush`, one per device, so it is tested, silenced and
removed like any webhook; the VAPID key is made by the control plane the
first time one is added. Phones need HTTPS (the tunnel or TLS), and iOS
needs the dashboard added to the Home Screen first. The editor's job
files are attached with the text (files or a folder) and read from them
only; `url_env` reads only `PUMASI_` variables; prune needs a Preview of
the same text first and also removes webhooks and file silences the file
does not name, so the export writes webhooks as `keep = true` tables. The
Playwright gate also covers the hold of a provider that returns wrong
results, from its failed honeypot to its release.

## 40. MicroVMs and old Intel Macs: warm guests with networks, snapshots, memory given back, fans (1.24)

Why: warm guests (1.14) serve only tasks without a network or GPUs, and
the first task of an image still boots cold; the warm pool takes up to a
quarter of the machine's memory, which hurts an 8 GB iMac; microVMs pass
no ICMP; and fans are not read anywhere, though a dead fan is what an
old Mac usually dies of.

- **Warm guests with networks:** every warm guest boots with a network
  card on the user-space gateway, closed until a task takes the guest;
  the task's allow list and caps then apply, so network tasks start warm
  too, on every backend.
- **Snapshots for first tasks:** a booted guest per kernel, CPU count and
  memory size is saved (Firecracker snapshots, QEMU's saved state) and
  restored instead of a cold boot. Virtualization.framework saves state
  only from macOS 14, so old Intel Macs on Big Sur keep the warm pool.
- **Memory given back:** a balloon device (Virtualization.framework's
  since macOS 11, virtio-balloon in QEMU, Firecracker's) shrinks idle
  warm guests, and the pool's size follows free memory rather than a
  fixed share.
- **ICMP:** echo requests through the gateway, with the same address
  rules and allow lists as TCP and UDP, so tools that ping first work.
- **Fans:** fan speeds from the SMC on Macs and from hwmon on Linux
  (`applesmc` for old Macs running Linux, phase 21's guide), in `top`,
  the dashboard and a new alert for a fan that stops while the machine is
  hot.

Gate: CI times a network task's start on a warm guest against a cold
boot on Linux (KVM) and expects well under half, restores a Firecracker
snapshot faster than a cold boot, sees a balloon return an idle guest's
memory, pings an allowed public address and fails on a private one, and
parses recorded SMC and hwmon fan readings. By hand: on the iMac, a
second network task starts in seconds, the pool shrinks when memory is
short, and its fan speed shows on the dashboard.

Done in 1.24.0 ([release notes](releases/v1.24.0.md),
[details](architecture.md#phase-40-microvms-and-old-intel-macs-124)).
What differs from the plan: Firecracker's warm guests get a card only
when they were booted for a network task, since its TAP devices are
made per guest and cannot be swapped when a snapshot loads, so its
snapshots and its guests for tasks without a network have none; QEMU and
Virtualization.framework give every warm guest a card. Snapshots are
Linux only: Firecracker, and QEMU only without KVM, since with KVM it
boots as fast as it restores (253 ms against 255 in CI); they are made the first time a size is needed
rather than ahead of time, keyed by CPUs, memory and the card, and kept
six at most; images are lengthened (sparsely) to 64 GiB so a restored
guest sees the size it was saved with, and larger ones boot cold. A
restore that fails turns snapshots off until the agent restarts, and
`PUMASI_VM_SNAPSHOTS=0` turns them off. The pool keeps 1 GiB or a tenth
of the memory free and takes at most half, and a ballooned guest counts
as 80 MiB; QEMU on Windows has no balloon (no QMP client there), and
Virtualization.framework's balloon is set but not read back. Windows
hosts ping IPv4 only, and GitHub's runners cannot ping out, so CI pings
an address on the list through a stand-in on this host (the gateway
test) and checks in the e2e test that a private address on the list and
an address off it are refused; the real public ping is checked by hand.
Fans come as a new agent message (minor 13) and with the metrics push;
the `fan` alert has no setting of its own: it follows the temperature
rule and fires after a minute at 0 rpm with a sensor at 80 °C or more,
since Apple Silicon laptops keep their fans still into the 70s. A hwmon
fan shows only once it has turned, because board chips list empty
headers at 0 rpm. Windows reads no fans.

## 41. GPUs: built-in GPU honeypots, what each task uses, GPU health (1.25)

Why: built-in honeypots (1.20) use no GPU, so GPU results are checked
only where an account added its own; the cluster sees how busy each GPU
is but not which task used it or how much memory (parts of GPUs share
memory on trust outside MPS); and a GPU that throws driver errors keeps
getting tasks.

- **Built-in GPU honeypots:** a WGSL compute shader with a seeded known
  answer for WebGPU tasks and a CUDA image pinned by digest for Docker
  GPU tasks, sent like the CPU ones and at the same rates.
- **GPU use per task:** per-process utilization and memory from NVML,
  DRM fdinfo (AMD and Intel on Linux) and Windows' per-process GPU
  counters, so each run shows GPU time and peak memory, and a task on a
  part of a GPU (`gpus = 0.5`) that went over its share is pointed out.
- **GPU health:** Xid errors, ECC errors where the GPU has them, throttle
  reasons and PCIe replays from NVML as events and alerts; a GPU with
  repeated errors is cordoned (its tasks go to other GPUs) until an admin
  clears it.
- **WebGPU:** more optional features where the adapter has them
  (timestamp queries, `float32-filterable`, compressed textures), and
  `wasi:webgpu` components if Wasmtime runs them by then (checked at the
  start of the phase).

Gate: CI catches a provider that fakes WebGPU results with a built-in GPU
honeypot on a software rasterizer, parses recorded NVML, fdinfo and
Windows counters per process, and cordons a GPU on a stand-in's Xid
errors. By hand: the RTX 3080's per-task memory in the job view; the
iMac's AMD GPU passes a GPU honeypot.

Done in 1.25.0 ([release notes](releases/v1.25.0.md),
[details](architecture.md#phase-41-gpus-125)).
What differs from the plan: GPU honeypots follow GPU tasks only where
there is one for the executor: WebGPU tasks (any GPU) and Docker tasks
on a node with an NVIDIA GPU Docker reaches; AMD under Docker and GPUs
passed to microVMs get the CPU honeypot as before. An account's own
honeypots still go first. Owner machines never get honeypots, so
`pumasi honeypot send NODE --gpu` (and the API and the dashboard's
checks page) sends one to any node by hand, which is how the iMac is
checked. The CUDA honeypot loads the driver's `libcuda` from Python's
ctypes in `python:3.12-slim` pinned by digest, with a PTX kernel the
driver compiles (sm_50 and up), so it needs no CUDA image; CI has no
NVIDIA GPU, so the PTX is checked by an interpreter in the tests and the
script against a stand-in `libcuda`. GPU use is read every metrics
sample (5 s), so a run's last seconds and runs shorter than a sample can
be missed; a Docker run's processes are its cgroup's, so Docker Desktop
and the WSL distro (whose containers Windows cannot see) and macOS get
the whole GPU's figures for a run that held it alone and nothing for a
shared one, and GPUs passed to microVMs are not measured. NVML gives no
per-process memory on Windows (WDDM), where the performance counters
answer instead. GPU health is NVIDIA only (NVML); Xid events need Linux
(NVML has no event sets on Windows), while ECC, throttling and PCIe
replays are polled wherever NVML runs. Corrected ECC errors and replays
are reported per hundred, a throttle reason once per ten minutes unless
another joins, and hardware errors are the Xids NVIDIA lists as such (48,
61 to 64, 74, 79, 92, 94, 95, 119 to 121, 140), uncorrected ECC errors and
a GPU lost. Health events need a 1.25 agent and control plane (minor 14);
cordons are kept in the store and reach the replicas, error counts are
kept in memory. WebGPU gains `timestamp-query` (with a timed dispatch),
`float32-filterable` and BC, ETC2 and ASTC compressed textures;
`wasi:webgpu` is not in Wasmtime 50, so components still have no GPU.

## 42. File store: datasets as folders on your machine, retention, sharing between accounts (1.26)

Why: datasets are reached with `store put`/`get`, the dashboard or S3
tools, never as a folder; every version is kept until removed by hand;
an account cannot let another read its dataset; and cache quotas and the
image cache are fixed (per node and account labels, 32 images for a
week).

- **Datasets as folders:** `pumasi ui` serves WebDAV at `/dav`
  (read-write, signed in with tickets or S3 keys), which Windows
  Explorer, macOS Finder and Linux file managers mount without extra
  software; `pumasi store mount` prints the steps for the machine it runs
  on.
- **Retention:** per dataset `keep = { versions = 5, days = 90 }` in the
  CLI, `cluster.toml` and the dashboard; jobs' output datasets go with
  the job (`--keep-jobs`) unless pinned.
- **Sharing:** `pumasi store share NAME ACCOUNT [--write]` lets another
  account mount, download or write a dataset through every path (jobs,
  S3, WebDAV); storage stays billed to the owner.
- **Cache quotas per dataset**, and the image cache's size and age set
  by the admin.

Gate: CI runs a WebDAV client suite against `/dav`, mounts it with davfs2
on Linux and the WebClient service on Windows, prunes versions by
retention, and reads a shared dataset from the other account (refused
without the grant). By hand: the owner maps the store as a drive on a
Windows PC and opens a job's output in Finder on the iMac.

Done in 1.26.0 ([release notes](releases/v1.26.0.md),
[details](architecture.md#phase-42-the-file-store-as-folders-retention-and-sharing-126)).
What differs from the plan: WebDAV maps the store onto the S3 gateway's
model, so a top-level folder is a dataset and every write (a file saved,
renamed, copied or deleted) commits a new version that replaces the one
the previous WebDAV or S3 write made, unless that one is pinned. What a
dataset cannot hold (empty folders, locks, properties clients set) is
kept in the dashboard's memory, so it goes when the dashboard restarts
and is not shared between dashboards. `Depth: infinity` is answered one
level deep. Sign-in takes a ticket as the password or an S3 key's id and
secret (Windows' credential dialog limits password length, so `pumasi
store mount --create-key` makes a key). The WebClient service needs
`BasicAuthLevel` 2 for Basic over plain http, and davfs2 on newer kernels
`buf_size 64` (its default buffer is smaller than the kernel's folder
reads); `store mount` prints both. CI runs all five litmus suites,
davfs2, rclone, S3-key sign-in, sharing and retention on Linux
(`scripts/webdav.sh`), and `net use` through WebClient on the Windows 11
(Arm) runner (`scripts/windows/webdav.ps1`; Windows Server's redirector
needs a reboot after it is installed). The owner of a dataset is the account of
its latest version (as billing already counted it); a write share's
versions are recorded as the owner's. Shares and pins go with a
dataset's last version, retention and the cache cap stay. The cluster's
default retention, set with `pumasi store keep --default`, applies to
datasets without their own; none means every version stays, as before.
The image cache keeps its old defaults (32 images, 7 days) until the
admin changes them, and adds an optional byte cap.

## 43. Windows and Docker networks: allow lists for Docker, an agent without administrator, service logs (1.27)

Why: Docker jobs get the whole internet or nothing, so the PCs whose
Docker is the WSL distro Pumasi manages (phase 27) cannot run a job with
an allow list; a Windows agent installs only as a LocalSystem service;
the service logs on macOS and Windows grow without bound (months on an
old iMac's small disk); and HCS and signing still wait on the outside.

- **Allow lists, caps and billed egress for Docker** where Pumasi owns
  the network setup: on Linux agents running as root and in Pumasi's WSL
  distro, the container starts without a network and gets a TAP device in
  its namespace on the same user-space gateway as microVMs (phase 34).
  Docker Desktop and rootless Docker keep refusing lists.
- **An agent without administrator on Windows:** `service install
  --user` runs the agent at sign-in as that user (a scheduled task), for
  WASM, WebGPU and microVMs where WHPX is already on.
- **Service logs:** every service's log rotates at a size cap on every
  OS, `pumasi service logs [ROLE] [-f]` shows it, and the Windows Event
  Log records starts, stops, upgrades and rollbacks.
- **HCS and signing, when the outside arrives:** the HCS backend if
  `boot-times.ps1` numbers from real PCs show it clearly faster, and
  signed binaries once SignPath approves (both as in phase 33).

Gate: CI runs a Docker job with an allow list as root on Linux and in
the WSL distro on a Windows runner (an allowed host answers, others and
private addresses fail, egress on the receipt), installs a user agent on
the Windows runner, and rotates a log at its cap. By hand: on the RTX
3080 PC, a Docker job reaches only its allow list.

Done in 1.27.0 ([release notes](releases/v1.27.0.md),
[details](architecture.md#phase-43-windows-and-docker-networks-a-user-agent-service-logs-127)).
What differs from the plan: the container does not get a TAP device made
on the host; it joins the network of a helper container that makes the
device itself and carries its frames to the agent's gateway over `docker
run -i`'s standard input and output. Everything goes through the Docker
CLI, so the agent never touches the host's network: on Linux it need not
be root (any rootful Docker engine works, with the agent run as root or
in the `docker` group), and on Windows the same path reaches the WSL
distro, which only its hidden account may enter. The helper's image is
the microVM guest init in a relay mode, imported once from the agent's
own binary (no registry). The agent probes the daemon at start and the
control plane places these runs only on nodes where it worked (label
`docker.net=true`); an `image` job with a list is no longer narrowed to
microVMs. Docker jobs with `network = true` and no list keep Docker's
bridge, unbilled, as before. The user agent starts from the user's `Run`
key, not a scheduled task: a sign-in trigger needs administrator. It is
a small supervisor that runs the agent in a child and starts it again
after an upgrade or a crash, and a console window may flash at sign-in.
systemd services keep the journal, which caps itself; the files of macOS
and Windows services and of the user agent rotate at 10 MiB (three old
ones kept). The Event Log entries are written with `eventcreate`. HCS
still waits for `boot-times.ps1` numbers from real PCs and signing for
SignPath's approval; neither has arrived, so both are left out, as in
1.17.

## 44. Operations and supply chain: leadership transfer, signed releases, upgrades across protocols (1.28)

Why: openraft 0.9 has no leadership transfer, so upgrades restart the
leader to make it step down; openraft 0.10 is out and has one. A change
of agent protocol still sends the control plane to be upgraded by hand.
`upgrade latest` trusts whatever GitHub serves with a matching
`SHA256SUMS` from the same release; the research asked for signed
releases and TUF-style updates. Tickets made before a replica moved list
its old address; chrono and chrono-tz are ignored as unmaintained in
cargo-deny until the move to jiff; SCIM never creates accounts; and ACME
has no DNS-01, so no wildcard certificates.

- **openraft 0.10:** upgrades and `pumasi ha step-down` hand leadership
  to an up-to-date follower instead of restarting the leader; the stored
  log and state move over from 0.9 on first start, tested from a 1.27
  cluster's state.
- **Upgrades across a protocol change:** the control plane goes first,
  replicas one at a time, accepting the old protocol until the rollout's
  agents have moved.
- **Signed releases:** the release workflow signs `SHA256SUMS` with a
  project release key (Ed25519; the owner sets it once as a repository
  secret, until then releases stay as today) into metadata with the
  version and an expiry, so an old release cannot be served as the
  newest and a stale mirror is noticed; a signed key list lets the key
  be replaced. `upgrade latest`, `install.sh` and `install.ps1` check it
  against the public key in the binary.
- **Tickets that follow the cluster:** the CLI, dashboards and agents
  update their stored replica list when the membership changes, so
  tickets made before a move or a new replica keep working.
- **jiff instead of chrono and chrono-tz**, dropping both cargo-deny and
  cargo-audit exceptions.
- **SCIM creates accounts and access** (phase 17 leftover), and **ACME
  DNS-01** (Cloudflare's API and RFC 2136) for wildcard certificates.

Gate: CI rolls a three-replica cluster with a leadership transfer and no
failed job, upgrades across a stand-in protocol change, has `upgrade
latest` refuse a release whose signature is wrong, old or expired from a
local stand-in for GitHub, connects with a ticket made before a replica
moved, passes cargo-deny without the chrono exceptions, and gets a
wildcard certificate from Pebble over DNS-01. By hand: the owner sets the
release key secret (one `gh` command) and upgrades the home cluster from
the dashboard while the leader hands over.

Done in 1.28.0 ([release notes](releases/v1.28.0.md),
[details](architecture.md#phase-44-leadership-transfer-signed-releases-upgrades-across-protocols-128)).
What differs from the plan: nothing in the stored state needed moving;
openraft 0.10 reads 1.27's log, vote and snapshots as they are (a test
opens a 1.27 store), and the replica messages keep 1.27's layout so the
two talk during a rolling upgrade, with leadership transfer as a message
of its own (pre-vote stays off, as 0.9 had none). A protocol-changing
rollout needs the control plane's own binary in it, not a flag, and it
cannot start with canaries; the agents wait in the rollout as "waiting"
until a control plane that speaks the protocol leads. The release
signature is not TUF: one Ed25519 signature over a small JSON document
(tag, `SHA256SUMS` digest, issued, expires after 45 days) as
`release.json`, re-signed weekly for the newest release by a scheduled
workflow, and a `keys.json` signed by a trusted key adds keys for
rotation. Signatures are made with `openssl` in CI (the key is a PKCS#8
PEM file `pumasi release keygen` writes), `install.sh` checks them with
`openssl` or an installed pumasi, and `install.ps1` only with an
installed pumasi, because Windows PowerShell has no Ed25519; a first
install on Windows relies on HTTPS and `SHA256SUMS`, as before. Tickets
follow the cluster through a new `Replicas` call: the CLI rewrites the
ticket file it read at most every 10 minutes, the dashboard every 5.
chrono stays in the tree through iroh-blobs, tokio-rustls-acme and
dcap-qvl (openraft 0.10 no longer pulls it), so only the chrono-tz
exception went; chrono's stays with a new reason. SCIM gives access by
counting the groups it pushed at sign-in and by making personal accounts
(`submitter:@user`) when people are provisioned; it still creates no
ticket, since a ticket is a secret nobody would receive. DNS-01 talks
to Cloudflare's API and sends RFC 2136 updates with a hand-written TSIG
(HMAC-SHA256) signer; the Pebble test uses stand-ins for both. The
dashboard has no step-down button (the CLI and the API do it).

## 45. Providers: honeypots without a pattern, deposits, the confidential tier's leftovers (1.29)

Why: a honeypot always comes right after a real task, which a watchful
provider can notice, and built-in Docker and microVM honeypots use one
image; the research's deposit (part of earnings kept as a bond instead
of staking) is not there; and the confidential tier has no scratch disk,
no network, no minimum firmware policy, and loses its leases when the
control plane restarts. This matters once outside providers are
invited, which is why it comes last.

- **Honeypots without a pattern:** honeypots also go at random times
  while a node is idle and between real tasks, with lengths drawn from
  the node's recent real tasks; built-in ones pick from a few common base
  images (pinned by digest) to match the real task's; account honeypots
  may read pinned dataset versions from the store.
- **Deposits:** a share of each provider's earnings (`--deposit 10%`, up
  to a cap) is held as a bond, forfeited on a failed honeypot or a
  proven mismatch, and released after a period without strikes or when
  the provider leaves in good standing.
- **The confidential tier:** an encrypted scratch disk (its key released
  with the others), a minimum SEV-SNP TCB version and pinned TDX RTMR0,
  leases kept across a restart or failover, and a network through allow
  lists (the gateway sees addresses, the guest speaks TLS).
- **Score counters** written as they change in compact records, like the
  limits of 1.19, rather than every 5 minutes.

Gate: CI catches a provider that cheats only on tasks that do not follow
another task, holds and forfeits a deposit, runs the confidential stand-in
with a scratch disk and a network allow list, refuses a recorded report
below the TCB minimum, and keeps a confidential lease through a leader
kill. By hand: an invited provider's deposit and score after a week.

## Not planned

- Long-running services (Deployments, Services, ingress): Pumasi stays a
  batch system, as decided in the research.
- MicroVMs on macOS 10.15 (Virtualization.framework needs macOS 11);
  Catalina Macs stay WASM-only, or run Linux (phase 21's guide).
- CUDA on Intel, AMD or Apple GPUs; those use WebGPU or, for AMD on Linux,
  ROCm images.
- NVIDIA confidential computing (GPUs in confidential jobs): it needs
  H100-class GPUs that neither the owner nor CI has.
- A paid third-party security audit and the 72-hour soak in the
  research's 1.0 gate: both need the owner's budget or machines (hosted
  runners stop at 6 hours), and are done when the owner asks.
- NVIDIA vGPU (it needs NVIDIA's licensed server software) and
  Windows-native executables (Windows machines run WASM, WebGPU, Linux
  images in WSL Docker and microVMs).
- SAML: OIDC covers the identity providers that offer SAML, and SAML's
  XML signatures are a common source of sign-in bypasses.
